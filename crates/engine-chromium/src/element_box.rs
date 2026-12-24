//! Where an element is in its document, for a screenshot of it. The page
//! stays where the person scrolled it (#795): Chromium also draws what lies
//! outside the view. What a scrolling part of the page cuts off it does not
//! draw, so only such parts move, until the screenshot is taken.

use clast_browser_engine::geometry::script;
use clast_browser_engine::{EngineError, Result, from_page_json};
use serde::Deserialize;
use serde_json::json;

use crate::{Shared, Tab, Undo};

/// Run on an element in the isolated world, with whether to `reveal` it: its
/// border box in the document's CSS pixels as `[left, top, width, height]`,
/// and whether that changed the page, which [`PUT_BACK`] undoes.
/// JSON, or `null` when the element left the document.
const MEASURE: &str = "function (reveal) {
    HELPERS;
    if (!this.isConnected) return 'null';
    // How far to scroll for the element's middle, or for the start of one
    // larger than the part. Nothing when all of it shows.
    const by = (start, size, from, room, scale) => {
        const before = (start - from) / scale;
        const spare = room - size / scale;
        if (before > -0.5 && before < spare + 0.5) return 0;
        return before - Math.max(spare, 0) / 2;
    };
    const moved = [];
    const shown = [];
    const seen = this.getBoundingClientRect();
    if (reveal && (seen.top < 0 || seen.left < 0
        || seen.bottom > innerHeight || seen.right > innerWidth)) {
        // Out of view, `content-visibility: auto` draws nothing. A paused
        // animation overrides it and leaves the page's DOM alone.
        const around = [];
        for (let n = this; n; n = up(n)) around.push(n);
        for (const n of [...around, ...this.querySelectorAll('*')]) {
            if (getComputedStyle(n).contentVisibility !== 'auto') continue;
            const show = n.animate({ contentVisibility: ['visible', 'visible'] }, 1000);
            show.pause();
            shown.push(show);
        }
    }
    for (let part = up(this); reveal && part; part = up(part)) {
        if (part === document.scrollingElement
            || (part.scrollWidth <= part.clientWidth && part.scrollHeight <= part.clientHeight)) {
            continue;
        }
        const el = this.getBoundingClientRect();
        const outer = part.getBoundingClientRect();
        const sx = outer.width / part.offsetWidth || 1;
        const sy = outer.height / part.offsetHeight || 1;
        const left = by(el.left, el.width, outer.left + part.clientLeft * sx, part.clientWidth, sx);
        const top = by(el.top, el.height, outer.top + part.clientTop * sy, part.clientHeight, sy);
        if (!left && !top) continue;
        const from = [part.scrollLeft, part.scrollTop];
        part.scrollBy({ left, top, behavior: 'instant' });
        const now = this.getBoundingClientRect();
        if (now.left === el.left && now.top === el.top) {
            // A fixed element does not move with the part.
            part.scrollTo({ left: from[0], top: from[1], behavior: 'instant' });
            continue;
        }
        moved.push({ part, left: from[0] - part.scrollLeft, top: from[1] - part.scrollTop });
    }
    if (reveal) globalThis.__clastRevealed = { moved, shown };
    const r = this.getBoundingClientRect();
    return JSON.stringify({ rect: [r.left + scrollX, r.top + scrollY, r.width, r.height],
        changed: moved.length + shown.length > 0 });
}";

/// Undoes what [`MEASURE`] changed. By distance: where the person scrolled a
/// part meanwhile, that stays.
const PUT_BACK: &str = "for (const show of globalThis.__clastRevealed?.shown ?? []) show.cancel();
for (const { part, left, top } of globalThis.__clastRevealed?.moved ?? []) {
    part.scrollBy({ left, top, behavior: 'instant' });
}
delete globalThis.__clastRevealed;";

#[derive(Deserialize)]
struct Measured {
    rect: [f64; 4],
    changed: bool,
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
