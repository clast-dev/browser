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

use clast_browser_engine::{EngineError, Result};
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::snapshot::{self, Document};
use crate::{
    HIT_CHECK, INPUT_WORLD, MAX_FRAME_DEPTH, Shared, Tab, keys, lock_held, str_field, verdict,
};

/// How many frames of a page a snapshot reads; it marks the others unread.
const MAX_FRAMES: usize = 64;

/// How long a snapshot waits for one frame: a renderer that does not answer
/// leaves its frame unread, not the page.
const READ_WITHIN: Duration = Duration::from_secs(2);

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

/// Run on an element: whether the focus of its document is not in a frame.
const FOCUS_STAYS: &str = "function () {
    let at = document.activeElement;
    while (at?.shadowRoot?.activeElement) at = at.shadowRoot.activeElement;
    return ['IFRAME', 'FRAME'].includes(at?.tagName) ? 'elsewhere' : 'ok';
}";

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
    /// left out and marked in the document around it.
    pub(crate) async fn documents(
        &self,
        tab: &Tab,
        show_revealed_passwords: bool,
    ) -> Result<(Vec<Document>, Vec<Option<Arc<FrameDocument>>>)> {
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
                    .is_ok_and(|shown| shown.unwrap_or(false)),
                None => true,
            }
        });
        for (i, shown) in join_all(shown).await.into_iter().enumerate() {
            if !shown {
                for frame in documents[around[i]].frames.values_mut() {
                    if *frame == Some(i) {
                        *frame = None;
                    }
                }
            }
        }
        // A frame that crashed alone is left out; without the page's own
        // renderer the rest is gone as well.
        if self.cdp.crashed(&tab.session) {
            return Err(EngineError::PageCrashed);
        }
        Ok((documents, frames))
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

    /// Waits until the focus is in the document of `element`'s frame, so that
    /// a key or text does not go to another one. Where in it is the page's
    /// choice, as for an element outside a frame.
    pub(crate) async fn focus_reaches(&self, tab: &Tab, r: &str, element: &Element) -> Result<()> {
        let group = "clast-focus";
        let deadline = Instant::now() + REACH_WITHIN;
        let mut checks = Vec::new();
        let mut inner = element;
        while let Some(frame) = &inner.frame {
            if checks.is_empty() {
                checks.push((element, FOCUS_STAYS));
            }
            checks.push((&frame.element, FOCUSED));
            inner = &frame.element;
        }
        for (element, check) in checks {
            let holds = async {
                let object = self.isolated_element(tab, r, element, group).await?;
                while self.on_isolated(tab, &object, check, json!([])).await? != "ok" {
                    if Instant::now() >= deadline {
                        let why = "the focus is not in its frame";
                        return Err(EngineError::NotInteractable(r.to_owned(), why.into()));
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(())
            }
            .await;
            self.release(tab, element, group).await;
            holds?;
        }
        Ok(())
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
            for (object, [x, y]) in objects.iter().zip(&points) {
                let at = json!([{ "value": x }, { "value": y }]);
                let hit = self.on_isolated(tab, object, HIT_CHECK, at).await?;
                verdict(r, &hit, "ok")?;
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
    use super::*;
    use crate::Refs;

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
}
