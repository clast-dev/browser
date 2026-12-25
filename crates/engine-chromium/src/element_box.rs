//! Where an element is in its document, for a screenshot of it. The page
//! stays where the person scrolled it (#795): Chromium also draws what lies
//! outside the view. What a scrolling part of the page cuts off it does not
//! draw, so only such parts move, until the screenshot is taken.

use clast_browser_engine::geometry::script;
use clast_browser_engine::{EngineError, Result, from_page_json};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::OwnedMutexGuard;

use crate::{Shared, Tab, Undo};

/// Run on an element in the isolated world, with whether to `reveal` it: its
/// border box in the document's CSS pixels as `[left, top, width, height]`,
/// and whether that changed the page, which [`PUT_BACK`] undoes. JSON, or
/// `null` when the element left the document.
///
/// Calls go through the prototypes: a form answers `form.scrollBy` with its
/// control of that name.
const MEASURE: &str = "function (reveal) {
    HELPERS;
    if (!this.isConnected) return 'null';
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
        if (getComputedStyle(n).contentVisibility !== 'auto') return;
        // The page's own `!important` wins over an animation.
        const style = read(n, 'style', HTMLElement);
        const bare = !Element.prototype.hasAttribute.call(n, 'style');
        for (const [key, value] of Object.entries(frame)) {
            const name = key.replace(/[A-Z]/g, (c) => '-' + c.toLowerCase());
            const was = [style.getPropertyValue(name), style.getPropertyPriority(name)];
            revealed.styled.push({ n, style, bare, name, was });
            style.setProperty(name, value, 'important');
        }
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
        for (let n = this; n; n = up(n)) show(n);
        const shadow = read(this, 'shadowRoot');
        if (shadow) showInside(shadow);
        showInside(this);
    }

    // How a distance in `n` shows in the view: turned, scaled or flipped, as
    // an upside down list is.
    const mapOf = (n) => {
        const zoom = read(n, 'currentCSSZoom');
        let map = new DOMMatrix([zoom, 0, 0, zoom, 0, 0]);
        for (; n; n = up(n)) {
            const s = getComputedStyle(n);
            const own = new DOMMatrix();
            if (/^[^ ]+deg$/.test(s.rotate)) own.rotateSelf(parseFloat(s.rotate));
            const [x, y = x] = s.scale.split(' ').map(Number);
            if (x) own.scaleSelf(x, y);
            map = own.multiply(new DOMMatrix(s.transform)).multiply(map);
        }
        map.e = map.f = 0;
        return map;
    };
    for (let part = up(this); reveal && part; part = up(part)) {
        if (part === document.scrollingElement || !(part instanceof HTMLElement)) continue;
        const [width, height] = [read(part, 'clientWidth'), read(part, 'clientHeight')];
        if (read(part, 'scrollWidth') <= width && read(part, 'scrollHeight') <= height) continue;
        // The middle of what the part shows, without borders and scrollbars.
        const map = mapOf(part);
        const outer = rectOf(part);
        const inset = map.transformPoint({
            x: read(part, 'clientLeft') + (width - read(part, 'offsetWidth', HTMLElement)) / 2,
            y: read(part, 'clientTop') + (height - read(part, 'offsetHeight', HTMLElement)) / 2,
        });
        // How far the element's middle is from it, if the part cuts it off:
        // both in the part's own axes, which can be turned.
        const el = rectOf(this);
        const back = map.inverse();
        const off = back.transformPoint({
            x: el.left + el.width / 2 - outer.left - outer.width / 2 - inset.x,
            y: el.top + el.height / 2 - outer.top - outer.height / 2 - inset.y,
        });
        const cut = (by, size, room) => Math.abs(by) + size / 2 > room / 2 + 0.5 ? by : 0;
        const x = cut(off.x, Math.abs(back.a) * el.width + Math.abs(back.c) * el.height, width);
        const y = cut(off.y, Math.abs(back.b) * el.width + Math.abs(back.d) * el.height, height);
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

/// Undoes what [`MEASURE`] changed. By distance: where the person scrolled a
/// part meanwhile, that stays.
const PUT_BACK: &str =
    "for (const shown of globalThis.__clastRevealed?.shown ?? []) shown.cancel();
for (const { n, style, bare, name, was } of globalThis.__clastRevealed?.styled ?? []) {
    style.setProperty(name, ...was);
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
    _lock: OwnedMutexGuard<()>,
}

impl From<OwnedMutexGuard<()>> for Capturing {
    fn from(lock: OwnedMutexGuard<()>) -> Self {
        Self {
            put_back: None,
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
        let got = self
            .on_isolated(tab, &object, &script(MEASURE), json!([{ "value": reveal }]))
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
}
