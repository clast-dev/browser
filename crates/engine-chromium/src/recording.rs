//! A private recording frame cropped to a pinned, visible element.

use base64::Engine as _;
use clast_browser_engine::geometry::{Frame, script};
use clast_browser_engine::{ElementShot, EngineError, Result, Screenshot, from_page_json};
use serde::Deserialize;
use serde_json::json;

use crate::frames::Object;
use crate::{Shared, Tab, Undo, str_field};

const MAX_SIDE: f64 = 2048.0;
const MAX_PIXELS: f64 = 1920.0 * 1080.0;

// The element and listeners live in the isolated world. The listener keeps
// one point, and an idle or canceled sampler cannot keep tracking input.
const MEASURE: &str = r#"function () {
    HELPERS;
    if (!this.isConnected) return '"detached"';
    if (this.ownerDocument !== document) return '"unsupported"';
    for (let n = this; n; n = up(n)) {
        const s = getComputedStyle(n);
        if (s.rotate !== "none" || s.perspective !== "none" || s.offsetPath !== "none") return '"unsupported"';
        if (s.transform !== "none") {
            const m = new DOMMatrixReadOnly(s.transform);
            if (!m.is2D || m.b || m.c) return '"unsupported"';
        }
    }

    let pointer = globalThis.__clastRecordingPointer;
    const now = performance.now();
    if (pointer && pointer.until <= now) {
        pointer.stop();
        pointer = null;
    }
    if (!pointer) {
        const controller = new AbortController();
        pointer = {
            point: null, clickedUntil: 0, until: 0, timer: 0,
            stop() {
                controller.abort();
                clearTimeout(this.timer);
                this.point = null;
                delete globalThis.__clastRecordingPointer;
            },
        };
        globalThis.__clastRecordingPointer = pointer;
        const options = {capture: true, passive: true, signal: controller.signal};
        const clear = () => {
            pointer.point = null;
            pointer.clickedUntil = 0;
        };
        const track = (event) => {
            if (!event.isTrusted || performance.now() >= pointer.until) return;
            if (event.type === "click" ? event.detail === 0 : !event.isPrimary) return;
            if (event.type === "pointercancel" || event.type === "pointerout") {
                // A clipped screenshot shrinks the viewport for a moment, away
                // from a resting pointer. Only a pointer that moved has left.
                const last = pointer.point;
                const shrunk = last && event.clientX === last[0] && event.clientY === last[1] &&
                    (event.clientX >= innerWidth || event.clientY >= innerHeight);
                if (event.type === "pointercancel" || (!event.relatedTarget && !shrunk)) clear();
                return;
            }
            if (event.type === "click") pointer.clickedUntil = performance.now() + 350;
            pointer.point = [event.clientX, event.clientY, event.buttons !== 0];
        };
        for (const name of ["pointermove", "pointerdown", "pointerup", "pointercancel", "pointerout", "click"]) {
            addEventListener(name, track, options);
        }
        addEventListener("blur", event => {
            if (event.isTrusted && event.target === window) clear();
        }, options);
        addEventListener("pagehide", event => {
            if (event.isTrusted) pointer.stop();
        }, options);
    }
    pointer.until = now + 2000;
    clearTimeout(pointer.timer);
    pointer.timer = setTimeout(() => pointer.stop(), 2000);

    if (!this.checkVisibility({opacityProperty: true, visibilityProperty: true, contentVisibilityAuto: true})) {
        return '"offscreen"';
    }
    if (this.getClientRects().length !== 1 || visualViewport.scale !== 1) return '"unsupported"';
    const frame = frameOf(this);
    const [left, top, width, height] = frame.rect;
    const {offsetLeft: x, offsetTop: y, width: vw, height: vh} = visualViewport;
    if (left < x || top < y || left + width > x + vw || top + height > y + vh) return '"offscreen"';

    let position = getComputedStyle(this).position;
    for (let n = up(this); n && n !== document.documentElement; n = up(n)) {
        if (n === document.body && getComputedStyle(document.documentElement).overflow === "visible") break;
        const s = getComputedStyle(n);
        if (s.display === "contents") continue;
        const contains = s.transform !== "none" || s.scale !== "none" || s.translate !== "none" ||
            s.filter !== "none" || /paint|layout|strict|content/.test(s.contain) ||
            s.willChange.split(",").some(key =>
                /^(transform|perspective|filter|backdrop-filter|scale|translate|rotate)$/.test(key.trim()));
        if (!contains && (position === "fixed" || (position === "absolute" && s.position === "static"))) continue;
        position = s.position;
        if (s.display === "inline" || (s.overflowX === "visible" && s.overflowY === "visible")) continue;
        const box = n.getBoundingClientRect();
        const scaleX = n.offsetWidth ? box.width / n.offsetWidth : 1;
        const scaleY = n.offsetHeight ? box.height / n.offsetHeight : 1;
        const clipX = box.left + n.clientLeft * scaleX;
        const clipY = box.top + n.clientTop * scaleY;
        if ((s.overflowX !== "visible" && (left < clipX || left + width > clipX + n.clientWidth * scaleX)) ||
            (s.overflowY !== "visible" && (top < clipY || top + height > clipY + n.clientHeight * scaleY))) {
            return '"offscreen"';
        }
    }

    const content = boxOf(this, false);
    const point = pointer.point;
    return JSON.stringify({frame, scroll: [scrollX, scrollY], dpr: devicePixelRatio,
        content: [content.left, content.top, content.width, content.height],
        pointer: point && [point[0], point[1], point[2] || now < pointer.clickedUntil ? 1 : 0]});
}"#;

#[derive(Deserialize)]
struct Measured {
    frame: Frame,
    scroll: [f64; 2],
    dpr: f64,
    content: [f64; 4],
    pointer: Option<[f64; 3]>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Reading {
    Refusal(String),
    Measured(Measured),
}

impl Shared {
    async fn read_recording(&self, tab: &Tab, r: &str, object: &Object) -> Result<Measured> {
        let reply = self
            .on_isolated(tab, object, &script(MEASURE), json!([]))
            .await?;
        match from_page_json(&reply) {
            Ok(Reading::Measured(measured)) => Ok(measured),
            Ok(Reading::Refusal(refusal)) if refusal == "detached" => {
                Err(EngineError::StaleRef(r.to_owned()))
            }
            Ok(Reading::Refusal(refusal)) if refusal == "offscreen" => {
                Err(EngineError::NotInteractable(r.to_owned(), refusal))
            }
            Ok(Reading::Refusal(_)) => Err(EngineError::CannotCapture(
                "this element does not have a rectangular box in the main viewport".into(),
            )),
            Err(error) => Err(EngineError::Engine(format!("recording geometry: {error}"))),
        }
    }

    /// A sample under the tab's busy lock, which keeps input and navigations
    /// from going between its measurements and the capture.
    pub(crate) async fn recording_frame(
        &self,
        tab: &Tab,
        r: &str,
        revision: u64,
    ) -> Result<Screenshot> {
        let node = {
            let mut refs = tab.refs.lock().await;
            refs.enter(revision);
            refs.recording_node(r)?
        };
        let _capture = tab.capture.lock().await;
        if tab.pressed.load(std::sync::atomic::Ordering::Relaxed) || crate::lock_button(tab).down {
            return Err(EngineError::NotInteractable(
                r.to_owned(),
                "dragging".into(),
            ));
        }
        let group = "clast-recording";
        let _release = Undo::new(
            &self.cdp,
            tab,
            "Runtime.releaseObjectGroup",
            json!({ "objectGroup": group }),
        );
        let captured = async {
            let object = self.isolated_element(tab, r, &node, group).await?;
            let before = self.read_recording(tab, r, &object).await?;
            let [left, top, width, height] = before.frame.rect;
            let [sx, sy] = before.scroll;
            let [page_x, page_y] = [left + sx, top + sy];
            // Round inward so a fractional border cannot include the
            // neighboring pixels when Chromium rounds the clip.
            let [x, y] = [page_x.ceil(), page_y.ceil()];
            let w = (page_x + width).floor() - x;
            let h = (page_y + height).floor() - y;
            if w < 1.0 || h < 1.0 {
                return Err(EngineError::CannotCapture(
                    "the element crop is smaller than one pixel".into(),
                ));
            }
            if w.max(h) > MAX_SIDE || w * h > MAX_PIXELS {
                return Err(EngineError::CannotCapture(
                    "the element crop exceeds 2048 pixels per side or 2,073,600 pixels in area".into(),
                ));
            }
            tab.captured
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let shot = self
                .call(
                    tab,
                    "Page.captureScreenshot",
                    json!({
                        "format": "png", "captureBeyondViewport": false,
                        "clip": { "x": x, "y": y, "width": w, "height": h, "scale": before.dpr.recip() },
                    }),
                )
                .await?;
            // Re-read the same remote object; never locate a replacement.
            let after = self.read_recording(tab, r, &object).await?;
            if before.frame.rect != after.frame.rect
                || before.frame.style != after.frame.style
                || before.scroll != after.scroll
                || before.dpr != after.dpr
            {
                return Err(EngineError::NotInteractable(r.to_owned(), "moving".into()));
            }
            let png = base64::engine::general_purpose::STANDARD
                .decode(str_field(&shot, "data")?)
                .map_err(|error| EngineError::Engine(format!("screenshot data: {error}")))?;
            let mut size = [0; 8];
            size[..4].copy_from_slice(&(w as u32).to_be_bytes());
            size[4..].copy_from_slice(&(h as u32).to_be_bytes());
            if png.get(16..24) != Some(size.as_slice()) {
                return Err(EngineError::CannotCapture(
                    "Chromium returned a screenshot outside the requested crop".into(),
                ));
            }
            let pointer = before.pointer.and_then(|[px, py, active]| {
                let [px, py] = [px + sx - x, py + sy - y];
                (0.0 <= px && px < w && 0.0 <= py && py < h).then_some([px, py, active])
            });
            let [cx, cy, cw, ch] = before.content;
            let clip_x = |at: f64| (at + page_x - x).clamp(0.0, w);
            let clip_y = |at: f64| (at + page_y - y).clamp(0.0, h);
            let content = [
                clip_x(cx),
                clip_y(cy),
                clip_x(cx + cw) - clip_x(cx),
                clip_y(cy + ch) - clip_y(cy),
            ];
            Ok(Screenshot {
                png,
                revision,
                geometry: None,
                element: Some(ElementShot {
                    pointer,
                    scale: 1.0,
                    content,
                    observation: before.frame.observation(&tab.target, r, revision),
                }),
            })
        }
        .await;
        if tab.revision.get() != revision {
            return Err(EngineError::StaleRef(r.to_owned()));
        }
        captured
    }
}
