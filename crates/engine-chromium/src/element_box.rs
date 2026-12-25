//! Where an element is in its document, for a screenshot of it. The page
//! stays where the person scrolled it (#795): Chromium also draws what lies
//! outside the view. What a scrolling part of the page cuts off it does not
//! draw, so only such parts move, until the screenshot is taken.

use clast_browser_engine::geometry::script;
use clast_browser_engine::{EngineError, Result, from_page_json};
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::{Clipping, Object, Shared, Tab, Undo, str_field};

/// Run on an element in the isolated world, with whether to `reveal` it, and
/// then what [`Shared::closed_slots`] found: its border box in the document's
/// CSS pixels as `[left, top, width, height]`, and whether that changed the
/// page, which [`PUT_BACK`] undoes. JSON, or `null` when the element left the
/// document.
///
/// Calls go through the prototypes: a form answers `form.scrollBy` with its
/// control of that name.
const MEASURE: &str = "function (reveal, ...slotted) {
    HELPERS;
    if (!this.isConnected) return 'null';
    const slots = new Map();
    for (let i = 0; i < slotted.length; i += 2) slots.set(slotted[i], slotted[i + 1]);
    const above = (n) => {
        const slot = slots.get(n);
        // The page can have moved either meanwhile.
        return slot?.assignedNodes().includes(n) ? slot : up(n);
    };
    const rectOf = (n) => Element.prototype.getBoundingClientRect.call(n);
    const read = (n, name, of = Element) =>
        Object.getOwnPropertyDescriptor(of.prototype, name).get.call(n);
    const revealed = { moved: [], shown: [], styled: [] };
    // First: what follows can fail half way.
    if (reveal) globalThis.__clastRevealed = revealed;

    // Out of view, `content-visibility: auto` draws nothing. A paused
    // animation overrides it and leaves the page's DOM alone. The other
    // properties stand in for the containment that goes with it.
    const show = (n) => {
        const s = getComputedStyle(n);
        if (s.contentVisibility !== 'auto') return;
        const frame = { contentVisibility: 'visible' };
        if (s.filter === 'none') frame.filter = 'opacity(1)';
        if (s.display === 'block') frame.display = 'flow-root';
        // Not the shorthand, which reads as empty when the page set one of them.
        if (s.overflow === 'visible') frame.overflowX = frame.overflowY = 'clip';
        const shown = Element.prototype.animate.call(n, [frame, frame], 1000);
        shown.pause();
        revealed.shown.push(shown);
        // The page's own `!important` wins over an animation.
        const insisted = Object.entries(frame).filter(([key, value]) => s[key] !== value);
        const kind = [HTMLElement, SVGElement, MathMLElement].find((kind) => n instanceof kind);
        if (!insisted.length || !kind) return;
        const style = read(n, 'style', kind);
        const bare = !Element.prototype.hasAttribute.call(n, 'style');
        const set = insisted.map(([key, value]) => {
            const name = key.replace(/[A-Z]/g, (c) => '-' + c.toLowerCase());
            // Both properties of `overflow: var(…)` read as empty.
            const own = /^overflow-/.test(name) && !style.getPropertyValue(name)
                ? 'overflow' : name;
            const was = [own, style.getPropertyValue(own), style.getPropertyPriority(own)];
            return { name, value, was };
        });
        // Any change makes Chromium write the attribute anew, and it loses
        // `overflow: var(…)` with an `overflow-x` beside it.
        const text = Element.prototype.getAttribute.call(n, 'style');
        const lossy = /var\\(/.test(text);
        const styled = { n, style, bare, set, text: lossy ? text : null };
        revealed.styled.push(styled);
        for (const { name, value } of set) style.setProperty(name, value, 'important');
        styled.during = Element.prototype.getAttribute.call(n, 'style');
    };
    const showInside = (root) => {
        const kind = root instanceof ShadowRoot ? DocumentFragment : Element;
        for (const n of kind.prototype.querySelectorAll.call(root, '*')) {
            show(n);
            const shadow = read(n, 'shadowRoot');
            if (shadow) showInside(shadow);
        }
    };
    const seen = rectOf(this);
    if (reveal && (seen.top < 0 || seen.left < 0
        || seen.bottom > innerHeight || seen.right > innerWidth)) {
        for (let n = this; n; n = above(n)) show(n);
        const shadow = read(this, 'shadowRoot');
        if (shadow) showInside(shadow);
        showInside(this);
    }

    // A point of the view as an offset from the corner inside `n`'s border, in
    // `n`'s own axes. Only the browser knows every way to turn a part; it
    // tells an event, of a type that no listener of the page waits for, and
    // in a shadow root only while the event is on its way. It leaves the zoom
    // in, and without a `view` the display's density.
    const inside = (n, clientX, clientY) => {
        const type = 'clast-measure';
        let at;
        const zoom = read(n, 'currentCSSZoom');
        const listen = (event) => { at = [event.offsetX / zoom, event.offsetY / zoom]; };
        EventTarget.prototype.addEventListener.call(n, type, listen, { once: true });
        const event = new PointerEvent(type, { clientX, clientY, view: window });
        EventTarget.prototype.dispatchEvent.call(n, event);
        return at;
    };
    for (let part = above(this); reveal && part; part = above(part)) {
        if (part === document.scrollingElement || !(part instanceof HTMLElement)) continue;
        const [width, height] = [read(part, 'clientWidth'), read(part, 'clientHeight')];
        if (read(part, 'scrollWidth') <= width && read(part, 'scrollHeight') <= height) continue;
        const el = rectOf(this);
        const corners = [inside(part, el.left, el.top), inside(part, el.right, el.top),
            inside(part, el.left, el.bottom), inside(part, el.right, el.bottom)];
        // How far the element's middle is from the middle of what the part
        // shows, if the part cuts it off. A scrollbar can come `before` that.
        // In whole pixels: at a density of 2 half of one would shift the picture.
        const cut = (axis, before, room) => {
            const at = corners.map((corner) => corner[axis] - before);
            const [start, end] = [Math.min(...at), Math.max(...at)];
            return start < -0.5 || end > room + 0.5 ? Math.round((start + end - room) / 2) : 0;
        };
        const { borderLeftWidth, borderTopWidth } = getComputedStyle(part);
        const x = cut(0, read(part, 'clientLeft') - parseFloat(borderLeftWidth), width);
        const y = cut(1, read(part, 'clientTop') - parseFloat(borderTopWidth), height);
        if (!x && !y) continue;
        const at = () => [read(part, 'scrollLeft'), read(part, 'scrollTop')];
        const [left, top] = at();
        const scroll = (to) => Element.prototype.scrollTo.call(part, { ...to, behavior: 'instant' });
        scroll({ left: left + x, top: top + y });
        const now = rectOf(this);
        if (now.left === el.left && now.top === el.top) {
            // A fixed element does not move with the part.
            scroll({ left, top });
            continue;
        }
        const [toLeft, toTop] = at();
        revealed.moved.push({ part, left: left - toLeft, top: top - toTop });
    }
    const r = rectOf(this);
    return JSON.stringify({ rect: [r.left + scrollX, r.top + scrollY, r.width, r.height],
        changed: revealed.moved.length + revealed.shown.length > 0 });
}";

/// Run on a node in the isolated world: it and what is above it, for a slot
/// only `within` its shadow root, without those whose slot a script can see.
const ABOVE: &str = "function (within) {
    HELPERS;
    // Slots are assigned with the layout.
    Element.prototype.getBoundingClientRect.call(this);
    const end = within ? this.getRootNode().host : null;
    const found = [];
    for (let n = this; n && n !== end; n = up(n)) {
        if (!n.assignedSlot) found.push(n);
    }
    return found;
}";

/// Undoes what [`MEASURE`] changed. By distance: where the person scrolled a
/// part meanwhile, that stays.
const PUT_BACK: &str =
    "for (const shown of globalThis.__clastRevealed?.shown ?? []) shown.cancel();
for (const { n, style, bare, set, text, during } of globalThis.__clastRevealed?.styled ?? []) {
    const edited = Element.prototype.getAttribute.call(n, 'style') !== during;
    for (const { name } of set) style.removeProperty(name);
    for (const { was } of set) if (was[1]) style.setProperty(...was);
    // Last: a page's policy can refuse a style given as text.
    if (text !== null && !edited) Element.prototype.setAttribute.call(n, 'style', text);
    // Chromium removes only an attribute it has written, which reading it does.
    if (bare && Element.prototype.getAttribute.call(n, 'style') === '') {
        Element.prototype.removeAttribute.call(n, 'style');
    }
}
for (const { part, left, top } of globalThis.__clastRevealed?.moved ?? []) {
    Element.prototype.scrollBy.call(part, { left, top, behavior: 'instant' });
}
delete globalThis.__clastRevealed;";

#[derive(Deserialize)]
struct Measured {
    rect: [f64; 4],
    changed: bool,
}

/// The tab's capture lock, and what a screenshot of an element has to undo
/// before it lets go: the next picture must show the page as it was.
pub(crate) struct Capturing {
    /// Dropped first, being declared first.
    pub(crate) put_back: Option<Undo>,
    pub(crate) clipping: Option<Clipping>,
    _lock: OwnedMutexGuard<()>,
}

impl From<OwnedMutexGuard<()>> for Capturing {
    fn from(lock: OwnedMutexGuard<()>) -> Self {
        Self {
            put_back: None,
            clipping: None,
            _lock: lock,
        }
    }
}

impl Shared {
    /// Border box of the element behind `r` in document CSS pixels:
    /// `[x, y, width, height]`. Main-frame elements only: one inside a frame
    /// has other coordinates.
    pub(crate) async fn element_box(&self, tab: &Tab, r: &str) -> Result<[f64; 4]> {
        Ok(self.box_of(tab, r, false).await?.rect)
    }

    /// [`Self::element_box`], with the element in view in every part of the
    /// page that scrolls. Dropping the guard puts those back.
    pub(crate) async fn revealed_box(
        &self,
        tab: &Tab,
        r: &str,
    ) -> Result<([f64; 4], Option<Undo>)> {
        // First: the call can be dropped before the page's answer is in.
        let put_back = Undo::new(
            &self.cdp,
            tab,
            "Runtime.evaluate",
            json!({ "expression": PUT_BACK, "contextId": self.isolated_world(tab).await? }),
        );
        let measured = self.box_of(tab, r, true).await?;
        if measured.changed {
            return Ok((measured.rect, Some(put_back)));
        }
        put_back.disarm();
        Ok((measured.rect, None))
    }

    async fn box_of(&self, tab: &Tab, r: &str, reveal: bool) -> Result<Measured> {
        let element = self.page_element(tab, r).await?;
        let group = "clast-element-box";
        let object = self.isolated_element(tab, r, &element, group).await?;
        let got = async {
            let mut args = vec![json!({ "value": reveal })];
            if reveal {
                args.extend(self.closed_slots(tab, &object, group).await?);
            }
            self.on_isolated(tab, &object, &script(MEASURE), json!(args))
                .await
        }
        .await;
        let release = json!({ "objectGroup": group });
        let _ = self.call(tab, "Runtime.releaseObjectGroup", release).await;
        let measured = from_page_json::<Option<Measured>>(&got?)
            .map_err(|e| EngineError::Engine(format!("element box: {e}")))?
            .ok_or_else(|| EngineError::StaleRef(r.to_owned()))?;
        let [_, _, width, height] = measured.rect;
        if width < 1.0 || height < 1.0 {
            return Err(EngineError::NotInteractable(
                r.to_owned(),
                "the element has no size".into(),
            ));
        }
        Ok(measured)
    }

    /// The nodes at and above `object` that are slotted into a closed shadow
    /// root, each followed by its slot, as arguments of a call. `assignedSlot`
    /// hides such a slot from every script, DevTools do not (#809).
    async fn closed_slots(&self, tab: &Tab, object: &Object, group: &str) -> Result<Vec<Value>> {
        let world = self.isolated_world(tab).await?;
        let argument = |id: &str| json!({ "objectId": id });
        let mut slots = Vec::new();
        // Above a slot, only up to its host: that one is listed already.
        let mut from = vec![(object.id.clone(), false)];
        while let Some((id, within)) = from.pop() {
            let above = json!({
                "objectId": id,
                "functionDeclaration": script(ABOVE),
                "arguments": [{ "value": within }],
                "objectGroup": group,
            });
            let above = self.call(tab, "Runtime.callFunctionOn", above).await?;
            let above = json!({
                "objectId": str_field(&above["result"], "objectId")?,
                "ownProperties": true,
            });
            let above = self.call(tab, "Runtime.getProperties", above).await?;
            let nodes = above["result"].as_array().into_iter().flatten();
            let nodes = nodes
                .filter(|property| property["enumerable"] == true)
                .filter_map(|property| property["value"]["objectId"].as_str());
            let slot_of = async |node: &str| {
                let told = self.call(tab, "DOM.describeNode", argument(node)).await;
                let slot = told.ok()?["node"]["assignedSlot"]["backendNodeId"].as_i64()?;
                let slot = json!({
                    "backendNodeId": slot, "executionContextId": world, "objectGroup": group,
                });
                let slot = self.call(tab, "DOM.resolveNode", slot).await.ok()?;
                Some((argument(node), str_field(&slot["object"], "objectId").ok()?))
            };
            for (node, slot) in join_all(nodes.map(slot_of)).await.into_iter().flatten() {
                slots.extend([node, argument(&slot)]);
                from.push((slot, true));
            }
        }
        Ok(slots)
    }
}
