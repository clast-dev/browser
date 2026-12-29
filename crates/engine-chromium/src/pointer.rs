//! Mouse input at points in an element's own frame (#817): read the
//! element's geometry when the call runs, refuse a point the pointer cannot
//! reach, then send CDP mouse events at the mapped viewport points.

use std::sync::atomic::{AtomicBool, Ordering};

use clast_browser_engine::geometry::{
    Answer, FRAME, Frame, GEOMETRY, SETTLE_TRIES, answer_error, interpolate, script,
};
use clast_browser_engine::{
    EngineError, PointFrame, Pointer, Refusal, Result, TabId, from_page_json,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::frames::Element;
use crate::{ChromiumContext, Shared, Tab, Undo, engine, keys, lock_button, lock_held};

fn refused(r: &str, refusal: Refusal, detail: String) -> EngineError {
    clast_browser_engine::geometry::refused(r, refusal, detail, "cdp")
}

/// How long a drag that a navigation stopped holds its release for the new
/// document's parser.
const PARSE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Waits until the document a navigation committed during a drag has run
/// its parse-time scripts, or [`PARSE_WAIT`], or a dialog opens. Sent on the
/// commit, the release could land before the first script added a listener
/// for it, and the page never saw the button go up (#328). `events` was
/// subscribed before the drag, so the commit and its `DOMContentLoaded` are
/// in it, unless a busy stream dropped them: then the wait runs out.
pub(crate) async fn parsed(
    events: &mut tokio::sync::broadcast::Receiver<crate::cdp::Event>,
    tab: &Tab,
) {
    use tokio::sync::broadcast::error::RecvError;
    let mut loader: Option<String> = None;
    let parsed = async {
        loop {
            let event = match events.recv().await {
                Ok(event) if event.session.as_deref() == Some(&tab.session) => event,
                Ok(_) | Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            };
            let p = &event.params;
            match event.method.as_str() {
                "Page.frameNavigated" if p.pointer("/frame/parentId").is_none() => {
                    // A restored document ran its scripts long ago.
                    if p.get("type").and_then(Value::as_str) == Some("BackForwardCacheRestore") {
                        return;
                    }
                    loader = p
                        .pointer("/frame/loaderId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                "Page.lifecycleEvent"
                    if loader.is_some()
                        && p.get("name").and_then(Value::as_str) == Some("DOMContentLoaded")
                        && p.get("loaderId").and_then(Value::as_str) == loader.as_deref() =>
                {
                    return;
                }
                _ => {}
            }
        }
    };
    let mut shown = tab.revision.dialog();
    tokio::select! {
        biased;
        _ = crate::blocked(&mut shown) => {}
        _ = tokio::time::timeout(PARSE_WAIT, parsed) => {}
    }
}

/// The pointer button a tab's `Pointer::Down` left down, and where the
/// pointer last was while it is, so a release lands there.
#[derive(Default)]
pub(crate) struct Button {
    pub(crate) down: bool,
    pub(crate) at: [f64; 2],
    /// It is a finger on the screen, not a mouse button.
    pub(crate) touch: bool,
}

/// Run on an element in an isolated world, for an element screenshot: its
/// `frameOf` ([`clast_browser_engine::geometry::HELPERS`]), its content box as `[left, top, width, height]` from its
/// border box corner, the device pixel ratio, and whether a transform
/// keeps the image from showing the element's frame. JSON, or `null` when
/// the element left the document.
const OBSERVE: &str = "function () {
    HELPERS;
    if (!this.isConnected) return 'null';
    const c = boxOf(this, false);
    return JSON.stringify({ frame: frameOf(this),
        content: [c.left, c.top, c.width, c.height], dpr: devicePixelRatio,
        viewport: [innerWidth, innerHeight], zoom: visualViewport?.scale ?? 1,
        transformed: !!transformedBy(this) || this.ownerDocument !== document });
}";

/// One reading of [`OBSERVE`].
#[derive(Deserialize)]
pub(crate) struct Observed {
    pub(crate) frame: Frame,
    pub(crate) content: [f64; 4],
    pub(crate) dpr: f64,
    pub(crate) viewport: [f64; 2],
    pub(crate) zoom: f64,
    /// A rotation, skew, scale or frame: the image does not show the
    /// element's frame, so the screenshot carries no mapping.
    pub(crate) transformed: bool,
}

impl Observed {
    /// [`clast_browser_engine::ElementShot::observation`] for this reading
    /// of `r` in `tab`.
    pub(crate) fn observation(&self, tab: &Tab, r: &str) -> u64 {
        self.frame.observation(&tab.target, r, tab.revision.get())
    }

    /// The border box's width and height, in CSS pixels.
    pub(crate) fn size(&self) -> [f64; 2] {
        [self.frame.rect[2], self.frame.rect[3]]
    }
}

/// What [`ChromiumContext::place`] read: the points in the viewport, the
/// element's frame and the document both belong to.
pub struct Placed {
    pub points: Vec<[f64; 2]>,
    pub frame: Frame,
    pub revision: u64,
}

/// One mouse event at a viewport point, for [`ChromiumContext::mouse`].
#[derive(Debug, Clone, Copy)]
pub enum Mouse {
    Move([f64; 2]),
    /// Presses the left button.
    Down([f64; 2]),
    /// Releases it.
    Up([f64; 2]),
    /// The point, then the wheel's deltas.
    Wheel([f64; 2], [f64; 2]),
}

impl ChromiumContext {
    /// Sends one event of an agent's gesture, with the keys it holds down.
    /// A button left down is released by [`Context::release_keys`].
    ///
    /// [`Context::release_keys`]: clast_browser_engine::Context::release_keys
    pub async fn mouse(&self, tab: &TabId, event: Mouse) -> Result<()> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        if !matches!(event, Mouse::Up(_)) {
            self.hear_stops(&tab, &tab.session).await?;
        }
        let _aimed = self.aim(&tab).await;
        tab.mark_input();
        let modifiers = keys::modifiers(&lock_held(&tab));
        let send = |params: Value| self.call(&tab, "Input.dispatchMouseEvent", params);
        match event {
            Mouse::Move(at) => {
                let down = {
                    let mut button = lock_button(&tab);
                    button.at = at;
                    button.down
                };
                // Chromium starts an HTML drag only on a move that names the
                // button.
                let (button, buttons) = if down { ("left", 1) } else { ("none", 0) };
                send(json!({
                    "type": "mouseMoved", "x": at[0], "y": at[1],
                    "button": button, "buttons": buttons, "modifiers": modifiers,
                }))
                .await
                .map(drop)
            }
            Mouse::Down(at) => {
                // Recorded before the press: a call dropped midway still
                // gets the button released with the keys.
                *lock_button(&tab) = Button {
                    down: true,
                    at,
                    touch: false,
                };
                let pressed = send(json!({
                    "type": "mousePressed", "x": at[0], "y": at[1], "button": "left",
                    "buttons": 1, "clickCount": 1, "modifiers": modifiers,
                }))
                .await;
                if pressed.is_err() {
                    let _ = self.release_button(&tab).await;
                }
                pressed.map(drop)
            }
            Mouse::Up(at) => {
                *lock_button(&tab) = Button {
                    down: true,
                    at,
                    touch: false,
                };
                self.release_button(&tab).await
            }
            Mouse::Wheel(at, [dx, dy]) => {
                send(json!({
                    "type": "mouseWheel", "x": at[0], "y": at[1],
                    "deltaX": dx, "deltaY": dy, "modifiers": modifiers,
                }))
                .await?;
                self.wheel_lands(&tab).await;
                Ok(())
            }
        }
    }

    /// Whether a gesture left the button down in `tab`.
    pub async fn button_held(&self, tab: &TabId) -> Result<bool> {
        Ok(lock_button(&*self.tab(tab).await?).down)
    }

    /// Maps `points` in the frame of the element behind `r` to viewport
    /// points and checks that the pointer reaches each. With `scroll` it
    /// brings them (with no points, the element) into view first. For a host
    /// that sends the mouse events itself ([`ChromiumContext::mouse`]).
    pub async fn place(
        &self,
        tab: &TabId,
        r: &str,
        points: &[[f64; 2]],
        frame: PointFrame,
        scroll: bool,
    ) -> Result<Placed> {
        let tab = self.tab(tab).await?;
        let _busy = tab.turn().await?;
        let element = self
            .page_element(&tab, r)
            .await
            .map_err(EngineError::before_input)?;
        let geometry = |place: bool| json!([points, frame.border, frame.frac, place]);
        if scroll && points.is_empty() {
            let target = json!({ "backendNodeId": element.node });
            let scroll = "DOM.scrollIntoViewIfNeeded";
            self.on_element(&tab, r, &tab.session, scroll, target)
                .await?;
        } else if scroll {
            self.reveal(&tab, r, &element, geometry(false)).await?;
        }
        let revision = tab.revision.get();
        let (points, frame) = if points.is_empty() {
            (Vec::new(), self.frame(&tab, r, &element).await?)
        } else {
            let placed = self
                .run(&tab, r, &element, GEOMETRY, geometry(true))
                .await?;
            let frame = placed
                .frame
                .ok_or_else(|| EngineError::Engine("placement without a frame".into()))?;
            (placed.points, frame)
        };
        // A navigation since the ref was resolved makes it stale here.
        self.element(&tab, r)
            .await
            .map_err(EngineError::before_input)?;
        Ok(Placed {
            points,
            frame,
            revision,
        })
    }
}

impl Shared {
    /// Scrolls the smallest rectangle holding every point of `geometry`
    /// into view.
    async fn reveal(&self, tab: &Tab, r: &str, element: &Element, geometry: Value) -> Result<()> {
        let offsets = self.run(tab, r, element, GEOMETRY, geometry).await?.points;
        // In the border box.
        let (mut left, mut top, mut right, mut bottom) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for [x, y] in &offsets {
            (left, top) = (left.min(*x), top.min(*y));
            (right, bottom) = (right.max(*x), bottom.max(*y));
        }
        let rect = json!({ "x": left, "y": top, "width": (right - left).max(1.0), "height": (bottom - top).max(1.0) });
        self.on_element(
            tab,
            r,
            &tab.session,
            "DOM.scrollIntoViewIfNeeded",
            json!({ "backendNodeId": element.node, "rect": rect }),
        )
        .await
        .map(drop)
    }

    /// [`clast_browser_engine::Context::pointer`] on a loaded tab whose
    /// `busy` lock the caller holds.
    pub(crate) async fn point(
        &self,
        tab: &Tab,
        r: &str,
        pointer: &Pointer,
        frame: PointFrame,
    ) -> Result<()> {
        let finger = self.finger(tab, pointer)?;
        let element = self
            .page_element(tab, r)
            .await
            .map_err(EngineError::before_input)?;
        // First, before any scroll or mapping: points read off an image of
        // another frame shape are refused as that, not as whatever they now
        // miss (outside the box, covered).
        // Checked again after the scroll and after the hover move, which can
        // resize the element too.
        let observed = frame.observed;
        let stale = |now: &Frame| {
            observed.is_some_and(|o| now.observation(&tab.target, r, tab.revision.get()) != o)
        };
        let unobserved = |ran: &str| {
            refused(
                r,
                Refusal::GeometryChanged,
                format!(
                    "the element's frame no longer matches the observation the points \
                     were read from; {ran}"
                ),
            )
        };
        if observed.is_some() && stale(&self.frame(tab, r, &element).await?) {
            return Err(unobserved("no event was sent"));
        }
        let target = json!({ "backendNodeId": element.node });
        let points: Vec<[f64; 2]> = match pointer {
            Pointer::Click(p)
            | Pointer::Hover(p)
            | Pointer::Wheel(p, _)
            | Pointer::Down(p)
            | Pointer::Move(p)
            | Pointer::Up(p) => vec![*p],
            Pointer::Drag(path) if path.len() >= 2 => path.clone(),
            Pointer::Drag(_) => {
                return Err(EngineError::Engine("a drag needs two points".into()));
            }
            Pointer::ScrollIntoView => {
                return self
                    .on_element(tab, r, &tab.session, "DOM.scrollIntoViewIfNeeded", target)
                    .await
                    .map(drop);
            }
        };
        let geometry = |place: bool| json!([points, frame.border, frame.frac, place]);
        // Under a held finger that would undo what it scrolled.
        if !(finger && matches!(pointer, Pointer::Move(_) | Pointer::Up(_))) {
            self.reveal(tab, r, &element, geometry(false)).await?;
        }
        // Scrolling can change the layout (a scroll handler resizing the
        // element): map the points again, and place them, hit-test them and
        // read the frame they rest on in that same run.
        let placed = self.run(tab, r, &element, GEOMETRY, geometry(true)).await?;
        // A navigation since the ref was resolved makes it stale here.
        self.element(tab, r)
            .await
            .map_err(EngineError::before_input)?;
        if placed.frame.as_ref().is_some_and(&stale) {
            return Err(unobserved("only the scroll ran, no pointer event was sent"));
        }
        if finger {
            return self.touch(tab, pointer, &placed.points).await;
        }
        let held = keys::modifiers(&lock_held(tab));
        // A button held across calls stays down in every move. A finger is
        // none: the wheel turns beside it.
        let pressed = |button: &Button| button.down && !button.touch;
        let buttons = u8::from(pressed(&lock_button(tab)));
        let track = |p: [f64; 2]| {
            let mut button = lock_button(tab);
            if pressed(&button) {
                button.at = p;
            }
        };
        let at = |kind: &str, [x, y]: [f64; 2], extra: Value| {
            let mut event =
                json!({ "type": kind, "x": x, "y": y, "modifiers": held, "buttons": buttons });
            if let (Some(event), Value::Object(extra)) = (event.as_object_mut(), extra) {
                event.extend(extra);
            }
            event
        };
        let first = placed.points[0];
        let button = json!({ "button": "left", "clickCount": 1 });
        // Recorded before each dispatch: a call dropped or timed out after
        // the page got the move still has the button released there.
        track(first);
        // Chromium starts an HTML drag only on a move that names the button.
        let moving = match buttons {
            0 => json!({}),
            _ => json!({ "button": "left" }),
        };
        self.call(
            tab,
            "Input.dispatchMouseEvent",
            at("mouseMoved", first, moving),
        )
        .await?;
        match pointer {
            Pointer::Hover(_) | Pointer::ScrollIntoView | Pointer::Move(_) => return Ok(()),
            // A move or release of the held button is a drag step: an
            // element that follows the pointer moves under it by design, so
            // it is never chased like a hover (that would drag it again).
            Pointer::Up(_) => {
                // Still down in the record until the release went out: a
                // dialog may be the release's own, or one the page opened
                // just before it, which keeps it from being sent.
                let sent = AtomicBool::new(false);
                let up = at(
                    "mouseReleased",
                    first,
                    json!({ "button": "left", "buttons": 0, "clickCount": 1 }),
                );
                let released = self
                    .unless_dialog(tab, async {
                        sent.store(true, Ordering::Relaxed);
                        self.cdp
                            .call(Some(&tab.session), "Input.dispatchMouseEvent", up)
                            .await
                            .map_err(engine)
                    })
                    .await;
                if sent.into_inner()
                    && matches!(released, Ok(_) | Err(EngineError::DialogOpened(_)))
                {
                    lock_button(tab).down = false;
                }
                return released.map(drop);
            }
            _ => {}
        }
        // The move may have changed the page: a hover style that lifts the
        // element, or a popup over it. Map the points again in the hovered
        // page, and follow the element if it moved; a point it can no longer
        // reach is refused. The move ran, so the refusal is never one that
        // promises nothing did.
        let changed = |detail: String| {
            refused(
                r,
                Refusal::GeometryChanged,
                format!("after the pointer moved there, {detail}; only the move ran"),
            )
        };
        // Each move that follows the element runs page handlers too, so map
        // again after it, until the point holds still under the pointer.
        let mut hovered = first;
        let mut settled = None;
        for _ in 0..SETTLE_TRIES {
            let placed = match self.run(tab, r, &element, GEOMETRY, geometry(true)).await {
                Err(EngineError::PointRefused(_, _, detail)) => {
                    return Err(changed(detail.trim_end_matches(" (input: cdp)").to_owned()));
                }
                placed => placed?,
            };
            let now = placed.points[0];
            if (now[0] - hovered[0]).hypot(now[1] - hovered[1]) <= 0.5 {
                settled = Some(placed);
                break;
            }
            track(now);
            self.call(
                tab,
                "Input.dispatchMouseEvent",
                at("mouseMoved", now, json!({})),
            )
            .await?;
            hovered = now;
        }
        let placed = settled.ok_or_else(|| {
            changed(format!(
                "the element kept moving under it ({SETTLE_TRIES} tries)"
            ))
        })?;
        let frame = placed
            .frame
            .ok_or_else(|| EngineError::Engine("placement without a frame".into()))?;
        // The hover may have resized it; nothing was pressed yet.
        if stale(&frame) {
            return Err(unobserved("only the move ran, nothing was pressed"));
        }
        let first = placed.points[0];
        match pointer {
            // Answered after the first move, above.
            Pointer::Hover(_) | Pointer::ScrollIntoView | Pointer::Move(_) | Pointer::Up(_) => {
                Ok(())
            }
            Pointer::Down(_) => {
                // Recorded before the press: a call dropped midway still
                // gets the button released with the keys.
                *lock_button(tab) = Button {
                    down: true,
                    at: first,
                    touch: false,
                };
                let pressed = self
                    .call(
                        tab,
                        "Input.dispatchMouseEvent",
                        at(
                            "mousePressed",
                            first,
                            json!({ "button": "left", "buttons": 1, "clickCount": 1 }),
                        ),
                    )
                    .await;
                if pressed.is_err() {
                    // The press may have taken effect before the call failed
                    // or timed out: release it, as a failed key hold does,
                    // after the dialog the press opened, if any.
                    lock_button(tab).down = false;
                    let _ = self
                        .release_input(
                            tab,
                            "Input.dispatchMouseEvent",
                            at(
                                "mouseReleased",
                                first,
                                json!({ "button": "left", "buttons": 0, "clickCount": 1 }),
                            ),
                        )
                        .await;
                }
                pressed.map(drop)
            }
            Pointer::Click(_) => {
                let release = Undo::new(
                    &self.cdp,
                    tab,
                    "Input.dispatchMouseEvent",
                    at("mouseReleased", first, button.clone()),
                );
                // `buttons` says the left button is down, as a person's
                // press does; pages that test `buttons & 1` see the press.
                self.call(
                    tab,
                    "Input.dispatchMouseEvent",
                    at(
                        "mousePressed",
                        first,
                        json!({ "button": "left", "buttons": 1, "clickCount": 1 }),
                    ),
                )
                .await?;
                release.disarm();
                self.call(
                    tab,
                    "Input.dispatchMouseEvent",
                    at("mouseReleased", first, button),
                )
                .await
                .map(drop)
            }
            Pointer::Wheel(_, [dx, dy]) => self
                .call(
                    tab,
                    "Input.dispatchMouseEvent",
                    at("mouseWheel", first, json!({ "deltaX": dx, "deltaY": dy })),
                )
                .await
                .map(drop),
            Pointer::Drag(_) => {
                let down = json!({ "button": "left", "buttons": 1, "clickCount": 1 });
                // The document the drag runs in: a navigation to another
                // one (the page's own, from a handler) interrupts it.
                let revision = tab.revision.get();
                let navigated = || {
                    EngineError::Interrupted(
                        "the page navigated to another document during the drag; it stopped \
                         after the event in flight and the button was released where the \
                         pointer was. Take a new snapshot before retrying (input: cdp)"
                            .into(),
                    )
                };
                let mut release = Undo::new(
                    &self.cdp,
                    tab,
                    "Input.dispatchMouseEvent",
                    at("mouseReleased", first, button.clone()),
                );
                // Before the press: the new document's events must not be
                // missed while the drag runs.
                let mut events = self.cdp.subscribe();
                self.call(
                    tab,
                    "Input.dispatchMouseEvent",
                    at("mousePressed", first, down.clone()),
                )
                .await?;
                let mut last = first;
                for p in interpolate(&placed.points) {
                    // Every point was mapped with one reading of the
                    // element; after the press and each move, it must still
                    // hold before the next move. A change made by the last
                    // move does not undo a drag that ran in full.
                    let now = self.frame(tab, r, &element).await;
                    if tab.revision.get() != revision {
                        // Dropping the guard releases where the last event
                        // went, in the new document, once it can see it.
                        parsed(&mut events, tab).await;
                        drop(release);
                        return Err(navigated());
                    }
                    if now?.changed_from(&frame) {
                        release.disarm();
                        self.call(
                            tab,
                            "Input.dispatchMouseEvent",
                            at("mouseReleased", last, button.clone()),
                        )
                        .await?;
                        return Err(refused(
                            r,
                            Refusal::GeometryChanged,
                            "the element moved, resized or changed shape during the drag; \
                             the button was released"
                                .into(),
                        ));
                    }
                    // The guard moves first: a call dropped while this move
                    // is in flight releases where the move lands. Dropping
                    // the old guard would send its release.
                    let moved_release = Undo::new(
                        &self.cdp,
                        tab,
                        "Input.dispatchMouseEvent",
                        at("mouseReleased", p, button.clone()),
                    );
                    std::mem::replace(&mut release, moved_release).disarm();
                    let moved = self
                        .call(
                            tab,
                            "Input.dispatchMouseEvent",
                            at("mouseMoved", p, down.clone()),
                        )
                        .await;
                    if moved.is_err() && tab.revision.get() != revision {
                        parsed(&mut events, tab).await;
                        drop(release);
                        return Err(navigated());
                    }
                    moved?;
                    last = p;
                }
                release.disarm();
                self.call(
                    tab,
                    "Input.dispatchMouseEvent",
                    at("mouseReleased", last, button.clone()),
                )
                .await
                .map(drop)
            }
        }
    }

    /// Runs `function` on the element in the isolated world and decodes its
    /// answer, mapping a refusal to its error.
    async fn run(
        &self,
        tab: &Tab,
        r: &str,
        element: &Element,
        function: &str,
        args: Value,
    ) -> Result<Answer> {
        let group = "clast-pointer";
        let object = self.isolated_element(tab, r, element, group).await?;
        let args: Vec<Value> = args
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| json!({ "value": v }))
            .collect();
        let function = format!(
            "function (...args) {{ globalThis.__clastPasswordFields.mark(this); return ({}).apply(this, args); }}",
            script(function)
        );
        let got = self.on_isolated(tab, &object, &function, json!(args)).await;
        let _ = self
            .call(
                tab,
                "Runtime.releaseObjectGroup",
                json!({ "objectGroup": group }),
            )
            .await;
        let answer: Answer = from_page_json(&got?)
            .map_err(|e| EngineError::Engine(format!("pointer check: {e}")))?;
        match answer_error(r, &answer, "cdp") {
            Some(e) => Err(e),
            None => Ok(answer),
        }
    }

    /// One reading of [`OBSERVE`] on the element behind `r`, for an element
    /// screenshot.
    pub(crate) async fn observe(&self, tab: &Tab, r: &str) -> Result<Observed> {
        let element = &self.page_element(tab, r).await?;
        let group = "clast-pointer";
        let object = self.isolated_element(tab, r, element, group).await?;
        let got = self
            .on_isolated(tab, &object, &script(OBSERVE), json!([]))
            .await;
        let _ = self
            .call(
                tab,
                "Runtime.releaseObjectGroup",
                json!({ "objectGroup": group }),
            )
            .await;
        from_page_json::<Option<Observed>>(&got?)
            .map_err(|e| EngineError::Engine(format!("element observation: {e}")))?
            .ok_or_else(|| EngineError::StaleRef(r.to_owned()))
    }

    /// One reading of [`FRAME`], to tell whether the mapping still holds.
    async fn frame(&self, tab: &Tab, r: &str, element: &Element) -> Result<Frame> {
        let group = "clast-pointer";
        let object = self.isolated_element(tab, r, element, group).await?;
        let got = self
            .on_isolated(tab, &object, &script(FRAME), json!([]))
            .await;
        let _ = self
            .call(
                tab,
                "Runtime.releaseObjectGroup",
                json!({ "objectGroup": group }),
            )
            .await;
        from_page_json::<Option<Frame>>(&got?)
            .map_err(|e| EngineError::Engine(format!("pointer frame: {e}")))?
            .ok_or_else(|| EngineError::StaleRef(r.to_owned()))
    }
}
