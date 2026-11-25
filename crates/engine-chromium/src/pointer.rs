//! Mouse input at points in an element's own frame (#817): read the
//! element's geometry when the call runs, refuse a point the pointer cannot
//! reach, then send CDP mouse events at the mapped viewport points.

use clast_browser_engine::{EngineError, PointFrame, Pointer, Refusal, Result};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Shared, Tab, Undo, keys, lock_button, lock_held};

/// The pointer button a tab's `Pointer::Down` left down, and where the
/// pointer last was while it is, so a release lands there.
#[derive(Default)]
pub(crate) struct Button {
    pub(crate) down: bool,
    pub(crate) at: [f64; 2],
}

/// Run on an element in an isolated world with `(points, border, frac,
/// place)`: the points as offsets from the element's border box corner,
/// after checking that its frame maps onto the viewport. With `place`, in
/// the same run, what `placeOf` ([`HELPERS`]) answers for those offsets.
/// A point on the box's far edge is moved half a pixel inside it, since
/// that edge belongs to the next box. JSON: `{status, …}`.
const GEOMETRY: &str = "function (points, border, frac, place) {
    HELPERS;
    if (!this.isConnected) return JSON.stringify({ status: 'detached' });
    if (this.ownerDocument !== document) return JSON.stringify({ status: 'in_frame' });
    const turned = transformedBy(this);
    if (turned) return JSON.stringify({ status: 'transformed', by: turned });
    const { left, top, width, height } = boxOf(this, border);
    if (width <= 0 || height <= 0) {
        return JSON.stringify({ status: 'outside', why: 'the box is empty' });
    }
    const out = [];
    for (const [x, y] of points) {
        const ox = frac ? x * width : x;
        const oy = frac ? y * height : y;
        if (ox < 0 || oy < 0 || ox > width || oy > height) {
            return JSON.stringify({ status: 'outside',
                why: `(${x}, ${y}) is outside the ${width.toFixed(1)}x${height.toFixed(1)} box` });
        }
        const inside = (o, size) => (o > size - 0.5 ? Math.max(0, size - 0.5) : o);
        out.push([left + inside(ox, width), top + inside(oy, height)]);
    }
    if (!place) return JSON.stringify({ status: 'ok', points: out });
    return JSON.stringify(placeOf(this, out));
}";

/// Run on an element in an isolated world: its `frameOf` ([`HELPERS`]) now.
const FRAME: &str = "function () {
    HELPERS;
    if (!this.isConnected) return 'null';
    return JSON.stringify(frameOf(this));
}";

/// Run on an element in an isolated world, for an element screenshot: its
/// `frameOf`, its content box as `[left, top, width, height]` from its
/// border box corner, the device pixel ratio, and whether a transform
/// keeps the image from showing the element's frame. JSON, or `null` when
/// the element left the document.
const OBSERVE: &str = "function () {
    HELPERS;
    if (!this.isConnected) return 'null';
    const c = boxOf(this, false);
    return JSON.stringify({ frame: frameOf(this),
        content: [c.left, c.top, c.width, c.height], dpr: devicePixelRatio,
        transformed: !!transformedBy(this) || this.ownerDocument !== document });
}";

/// What the scripts above share; [`script`] puts it in for `HELPERS;`.
///
/// - `up`: the parent in the rendered (composed) tree: a slotted element's
///   slot, else its parent, else its shadow root's host.
/// - `frameOf`: what the element's frame's mapping to the viewport rests
///   on. Its border box, and as text its borders, padding, client box and
///   every transform and motion path up the rendered tree: a change to any
///   (a 180° turn, new padding) can move the frame without moving the box.
/// - `boxOf`: the border box (`border`) or the content box, as `{left,
///   top}` offsets from the border box corner and `{width, height}`.
/// - `transformedBy`: the element, or the ancestor, whose rotation, skew,
///   scale, depth, zoom or motion path keeps its frame from mapping onto
///   the viewport, described; `null` when there is none (a flat move is
///   fine).
/// - `placeOf`: offsets from the border box corner as viewport points,
///   every one on screen and on the element (or what it contains), with
///   the `frameOf` they were mapped with, from one reading.
const HELPERS: &str = "
    const describe = (n) => {
        let d = n.localName || n.nodeName.toLowerCase();
        if (n.id) d += '#' + n.id;
        for (const c of Array.from(n.classList || []).slice(0, 2)) d += '.' + c;
        return d.slice(0, 80);
    };
    const up = (n) => {
        if (n.assignedSlot) return n.assignedSlot;
        if (n.parentElement) return n.parentElement;
        const root = n.getRootNode();
        return root instanceof ShadowRoot ? root.host : null;
    };
    const frameOf = (el) => {
        const r = el.getBoundingClientRect();
        const s = getComputedStyle(el);
        let style = [s.borderLeftWidth, s.borderTopWidth, s.paddingLeft, s.paddingTop,
            s.paddingRight, s.paddingBottom, el.clientLeft, el.clientTop,
            el.clientWidth, el.clientHeight].join(' ');
        for (let n = el; n; n = up(n)) {
            const c = getComputedStyle(n);
            style += '|' + [c.transform, c.rotate, c.scale, c.translate, c.zoom,
                c.offsetPath, c.offsetDistance, c.offsetRotate].join(' ');
        }
        return { rect: [r.left, r.top, r.width, r.height], style };
    };
    const transformedBy = (el) => {
        for (let n = el; n; n = up(n)) {
            const s = getComputedStyle(n);
            const t = s.transform;
            const moved = /^matrix\\(1, 0, 0, 1, [^,]+, [^)]+\\)$/;
            if ((t !== 'none' && !moved.test(t))
                || (s.scale && s.scale !== 'none')
                || (s.rotate && s.rotate !== 'none')
                // A depth (third value) projects the box; a flat move is fine.
                || (s.translate && s.translate.trim().split(/\\s+/).length > 2)
                || (s.zoom && s.zoom !== '1' && s.zoom !== 'normal')
                // A motion path can turn the element with no transform set.
                || (s.offsetPath && s.offsetPath !== 'none')) {
                return describe(n);
            }
        }
        return null;
    };
    const boxOf = (el, border) => {
        const r = el.getBoundingClientRect();
        if (border) return { left: 0, top: 0, width: r.width, height: r.height };
        const s = getComputedStyle(el);
        const px = (v) => parseFloat(v) || 0;
        // A classic scrollbar sits between the padding and the border; the
        // client size leaves it out (it is whole pixels, so ignore under 1).
        // On the left (right to left), clientLeft counts it with the border.
        const gutter = (outer, client) => (client && outer - client > 1 ? outer - client : 0);
        const before = (client, edge) => (client - edge > 1 ? client - edge : 0);
        const bx = px(s.borderLeftWidth) + px(s.borderRightWidth);
        const by = px(s.borderTopWidth) + px(s.borderBottomWidth);
        return {
            left: px(s.borderLeftWidth) + px(s.paddingLeft)
                + before(el.clientLeft, px(s.borderLeftWidth)),
            top: px(s.borderTopWidth) + px(s.paddingTop)
                + before(el.clientTop, px(s.borderTopWidth)),
            // The gutter comes off the size once, on whichever side it sits.
            width: r.width - bx - px(s.paddingLeft) - px(s.paddingRight)
                - gutter(r.width - bx, el.clientWidth),
            height: r.height - by - px(s.paddingTop) - px(s.paddingBottom)
                - gutter(r.height - by, el.clientHeight),
        };
    };
    const placeOf = (el, offsets) => {
        const r = el.getBoundingClientRect();
        const w = document.documentElement.clientWidth;
        const h = document.documentElement.clientHeight;
        const points = offsets.map(([x, y]) => [r.left + x, r.top + y]);
        const root = el.getRootNode();
        const at = root.elementFromPoint ? root : document;
        for (const [x, y] of points) {
            if (x < 0 || y < 0 || x >= w || y >= h) {
                return { status: 'outside', why: 'the point is outside the viewport' };
            }
            const under = at.elementFromPoint(x, y);
            if (!under || (under !== el && !el.contains(under))) {
                return { status: 'covered', by: under ? describe(under) : 'nothing' };
            }
        }
        return { status: 'ok', points, frame: frameOf(el) };
    };
";

/// `body` with [`HELPERS`] in place of `HELPERS;`.
fn script(body: &str) -> String {
    body.replace("HELPERS;", HELPERS)
}

/// Longest step a drag takes between two pointer moves, in CSS pixels.
const DRAG_STEP: f64 = 8.0;
/// How often the pointer follows an element that moves as the pointer
/// arrives (a hover style) before the call gives up.
const SETTLE_TRIES: usize = 3;
/// Most moves a drag sends, so a long path cannot keep a tab busy.
const MAX_DRAG_MOVES: usize = 1024;

#[derive(Deserialize)]
struct Answer {
    status: String,
    #[serde(default)]
    points: Vec<[f64; 2]>,
    #[serde(default)]
    frame: Option<Frame>,
    #[serde(default)]
    by: Option<String>,
    #[serde(default)]
    why: Option<String>,
}

fn refused(r: &str, refusal: Refusal, detail: String) -> EngineError {
    EngineError::PointRefused(r.to_owned(), refusal, format!("{detail} (input: cdp)"))
}

/// Maps a script's refusal to its error; `None` when it went on.
fn answer_error(r: &str, a: &Answer) -> Option<EngineError> {
    let by = || a.by.clone().unwrap_or_default();
    Some(match a.status.as_str() {
        "ok" => return None,
        "detached" => EngineError::StaleRef(r.to_owned()),
        "in_frame" => refused(r, Refusal::InFrame, "the element is inside a frame".into()),
        "transformed" => refused(
            r,
            Refusal::Transformed,
            format!("{} is rotated, skewed, scaled or in 3D", by()),
        ),
        "outside" => refused(
            r,
            Refusal::OutsideBox,
            a.why.clone().unwrap_or_else(|| "outside the box".into()),
        ),
        "covered" => refused(r, Refusal::Covered, format!("{} covers the point", by())),
        other => EngineError::Engine(format!("pointer check answered {other}")),
    })
}

/// The moves along `path`, ending on each of its points in turn, no step
/// longer than [`DRAG_STEP`] unless that would pass [`MAX_DRAG_MOVES`]: then
/// each segment gets its share, and every point of the path is still on it.
/// The first point is left out (the press happens there).
fn interpolate(path: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let wanted: Vec<usize> = path
        .windows(2)
        .map(|p| {
            ((p[1][0] - p[0][0]).hypot(p[1][1] - p[0][1]) / DRAG_STEP)
                .ceil()
                .max(1.0) as usize
        })
        .collect();
    let total: usize = wanted.iter().sum();
    // Over the cap: one move per segment first (it ends on its point), then
    // the rest of the budget in proportion to what each segment wanted.
    let segments = wanted.len();
    let spare = MAX_DRAG_MOVES.saturating_sub(segments);
    let mut moves = Vec::new();
    for (pair, wanted) in path.windows(2).zip(wanted) {
        let steps = if total > MAX_DRAG_MOVES {
            1 + (wanted - 1) * spare / (total - segments)
        } else {
            wanted
        };
        let ([x0, y0], [x1, y1]) = (pair[0], pair[1]);
        for i in 1..steps {
            let t = i as f64 / steps as f64;
            moves.push([x0 + (x1 - x0) * t, y0 + (y1 - y0) * t]);
        }
        moves.push([x1, y1]);
    }
    moves
}

/// One reading of [`FRAME`].
#[derive(Deserialize)]
struct Frame {
    rect: [f64; 4],
    style: String,
}

/// One reading of [`OBSERVE`].
#[derive(Deserialize)]
pub(crate) struct Observed {
    frame: Frame,
    pub(crate) content: [f64; 4],
    pub(crate) dpr: f64,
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

impl Frame {
    /// A fingerprint of the frame's shape, not its place: the tab, the
    /// ref, the page revision, the box's size, and the element's own
    /// borders, padding and client box. Scrolling or moving the element,
    /// by layout or by a translation, keeps it; resizing it does not. A
    /// transform that turns or scales it is refused as `transformed` on
    /// its own. FNV-1a, so that it stays the same across builds.
    fn observation(&self, target: &str, r: &str, revision: u64) -> u64 {
        let [_, _, width, height] = self.rect;
        let own = self.style.split('|').next().unwrap_or_default();
        let text = format!("{target}|{r}|{revision}|{width:.2}|{height:.2}|{own}");
        text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, b| {
            (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    fn changed_from(&self, earlier: &Frame) -> bool {
        self.style != earlier.style
            || self
                .rect
                .iter()
                .zip(earlier.rect)
                .any(|(a, b)| (a - b).abs() > 0.5)
    }
}

impl Shared {
    /// [`clast_browser_engine::Context::pointer`] on a loaded tab whose
    /// `busy` lock the caller holds.
    pub(crate) async fn point(
        &self,
        tab: &Tab,
        r: &str,
        pointer: &Pointer,
        frame: PointFrame,
    ) -> Result<()> {
        let node = self.element(tab, r).await?;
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
        if observed.is_some() && stale(&self.frame(tab, r, node).await?) {
            return Err(unobserved("no event was sent"));
        }
        let target = json!({ "backendNodeId": node });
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
                    .on_element(tab, r, "DOM.scrollIntoViewIfNeeded", target)
                    .await
                    .map(drop);
            }
        };
        let geometry = |place: bool| json!([points, frame.border, frame.frac, place]);
        let offsets = self
            .run(tab, r, node, GEOMETRY, geometry(false))
            .await?
            .points;
        // The smallest rectangle holding every point, in the border box.
        let (mut left, mut top, mut right, mut bottom) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for [x, y] in &offsets {
            (left, top) = (left.min(*x), top.min(*y));
            (right, bottom) = (right.max(*x), bottom.max(*y));
        }
        let rect = json!({ "x": left, "y": top, "width": (right - left).max(1.0), "height": (bottom - top).max(1.0) });
        self.on_element(
            tab,
            r,
            "DOM.scrollIntoViewIfNeeded",
            json!({ "backendNodeId": node, "rect": rect }),
        )
        .await?;
        // Scrolling can change the layout (a scroll handler resizing the
        // element): map the points again, and place them, hit-test them and
        // read the frame they rest on in that same run.
        let placed = self.run(tab, r, node, GEOMETRY, geometry(true)).await?;
        // A navigation since the ref was resolved makes it stale here.
        self.element(tab, r).await?;
        if placed.frame.as_ref().is_some_and(&stale) {
            return Err(unobserved("only the scroll ran, no pointer event was sent"));
        }
        let held = keys::modifiers(&lock_held(tab));
        // A button held across calls stays down in every move.
        let buttons = u8::from(lock_button(tab).down);
        let track = |p: [f64; 2]| {
            let mut button = lock_button(tab);
            if button.down {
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
        self.call(
            tab,
            "Input.dispatchMouseEvent",
            at("mouseMoved", first, json!({})),
        )
        .await?;
        match pointer {
            Pointer::Hover(_) | Pointer::ScrollIntoView | Pointer::Move(_) => return Ok(()),
            // A move or release of the held button is a drag step: an
            // element that follows the pointer moves under it by design, so
            // it is never chased like a hover (that would drag it again).
            Pointer::Up(_) => {
                // Still down in the record until the release went out.
                self.call(
                    tab,
                    "Input.dispatchMouseEvent",
                    at(
                        "mouseReleased",
                        first,
                        json!({ "button": "left", "buttons": 0, "clickCount": 1 }),
                    ),
                )
                .await?;
                lock_button(tab).down = false;
                return Ok(());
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
            let placed = match self.run(tab, r, node, GEOMETRY, geometry(true)).await {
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
                    let now = self.frame(tab, r, node).await;
                    if tab.revision.get() != revision {
                        // Dropping the guard releases where the last event
                        // went, in the new document.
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
        node: i64,
        function: &str,
        args: Value,
    ) -> Result<Answer> {
        let group = "clast-pointer";
        let object = self.isolated_element(tab, r, node, group).await?;
        let args: Vec<Value> = args
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| json!({ "value": v }))
            .collect();
        let got = self
            .on_isolated(tab, &object, &script(function), json!(args))
            .await;
        let _ = self
            .call(
                tab,
                "Runtime.releaseObjectGroup",
                json!({ "objectGroup": group }),
            )
            .await;
        let answer: Answer = serde_json::from_str(&got?)
            .map_err(|e| EngineError::Engine(format!("pointer check: {e}")))?;
        match answer_error(r, &answer) {
            Some(e) => Err(e),
            None => Ok(answer),
        }
    }

    /// One reading of [`OBSERVE`] on the element behind `r`, for an element
    /// screenshot.
    pub(crate) async fn observe(&self, tab: &Tab, r: &str) -> Result<Observed> {
        let node = self.element(tab, r).await?;
        let group = "clast-pointer";
        let object = self.isolated_element(tab, r, node, group).await?;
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
        serde_json::from_str::<Option<Observed>>(&got?)
            .map_err(|e| EngineError::Engine(format!("element observation: {e}")))?
            .ok_or_else(|| EngineError::StaleRef(r.to_owned()))
    }

    /// One reading of [`FRAME`], to tell whether the mapping still holds.
    async fn frame(&self, tab: &Tab, r: &str, node: i64) -> Result<Frame> {
        let group = "clast-pointer";
        let object = self.isolated_element(tab, r, node, group).await?;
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
        serde_json::from_str::<Option<Frame>>(&got?)
            .map_err(|e| EngineError::Engine(format!("pointer frame: {e}")))?
            .ok_or_else(|| EngineError::StaleRef(r.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_moves_in_short_steps_and_ends_on_its_last_point() {
        let moves = interpolate(&[[0.0, 0.0], [20.0, 0.0], [20.0, 4.0]]);
        assert_eq!(moves.last(), Some(&[20.0, 4.0]));
        assert!(moves.contains(&[20.0, 0.0]), "{moves:?}");
        let mut prev = [0.0, 0.0];
        for p in &moves {
            assert!((p[0] - prev[0]).hypot(p[1] - prev[1]) <= DRAG_STEP + 1e-9);
            prev = *p;
        }
    }

    #[test]
    fn a_very_long_drag_is_thinned_but_keeps_every_point_of_its_path() {
        let moves = interpolate(&[[0.0, 0.0], [100_000.0, 0.0]]);
        assert!(moves.len() <= MAX_DRAG_MOVES);
        assert_eq!(moves.last(), Some(&[100_000.0, 0.0]));

        // Back and forth across a wide canvas: past the cap, yet every
        // turning point stays on the path, in order.
        let path: Vec<[f64; 2]> = (0..200)
            .map(|i| [if i % 2 == 0 { 0.0 } else { 1000.0 }, i as f64])
            .collect();
        let moves = interpolate(&path);
        assert!(moves.len() <= MAX_DRAG_MOVES, "{}", moves.len());
        let mut at = 0;
        for point in &path[1..] {
            at += moves[at..].iter().position(|m| m == point).expect("kept") + 1;
        }

        // Uneven: a few long segments and many one-move ones stay capped.
        let mut path: Vec<[f64; 2]> = (0..11).map(|i| [(i % 2) as f64 * 1000.0, 0.0]).collect();
        path.extend((1..=245).map(|i| [0.0, i as f64]));
        assert_eq!(path.len(), 256, "the most a drag takes");
        let moves = interpolate(&path);
        assert!(moves.len() <= MAX_DRAG_MOVES, "{}", moves.len());
        assert_eq!(moves.last(), path.last());
    }

    #[test]
    fn an_observation_follows_the_frames_shape_not_its_place() {
        let frame = |rect: [f64; 4], style: &str| Frame {
            rect,
            style: style.into(),
        };
        let box_ = [10.0, 20.0, 300.0, 200.0];
        let seen = frame(box_, "5px|none").observation("T1", "e1", 2);
        // Scrolled, moved, or moved by a translation up the tree: the same.
        let moved = frame(
            [10.0, -480.0, 300.0, 200.0],
            "5px|matrix(1, 0, 0, 1, 0, 40)",
        );
        assert_eq!(moved.observation("T1", "e1", 2), seen);
        // Resized, restyled, another tab, ref or revision: not.
        for (f, t, r, rev) in [
            (frame([10.0, 20.0, 301.0, 200.0], "5px|none"), "T1", "e1", 2),
            (frame(box_, "6px|none"), "T1", "e1", 2),
            (frame(box_, "5px|none"), "T2", "e1", 2),
            (frame(box_, "5px|none"), "T1", "e2", 2),
            (frame(box_, "5px|none"), "T1", "e1", 3),
        ] {
            assert_ne!(f.observation(t, r, rev), seen, "{t} {r} {rev}");
        }
    }

    #[test]
    fn refusals_map_to_their_kinds_and_name_the_input_path() {
        let answer = |status: &str| Answer {
            status: status.into(),
            points: vec![],
            frame: None,
            by: Some("div#cover".into()),
            why: None,
        };
        assert!(answer_error("e1", &answer("ok")).is_none());
        assert!(matches!(
            answer_error("e1", &answer("detached")),
            Some(EngineError::StaleRef(_))
        ));
        match answer_error("e1", &answer("covered")) {
            Some(EngineError::PointRefused(_, Refusal::Covered, m)) => {
                assert!(m.contains("div#cover") && m.contains("input: cdp"), "{m}")
            }
            other => panic!("{other:?}"),
        }
        for (status, kind) in [
            ("in_frame", Refusal::InFrame),
            ("transformed", Refusal::Transformed),
            ("outside", Refusal::OutsideBox),
        ] {
            assert!(matches!(
                answer_error("e1", &answer(status)),
                Some(EngineError::PointRefused(_, k, _)) if k == kind
            ));
        }
    }
}
