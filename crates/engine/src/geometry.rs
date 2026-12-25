//! Placing points in an element's own frame (#817), shared by every engine
//! that sends pointer input: the page scripts that read and check the
//! element's geometry, what they answer, and the steps a drag takes.

use serde::Deserialize;

use crate::{EngineError, Refusal};

/// Run on an element in an isolated world with `(points, border, frac,
/// place)`: the points as offsets from the element's border box corner,
/// after checking that its frame maps onto the viewport. With `place`, in
/// the same run, what `placeOf` ([`HELPERS`]) answers for those offsets.
/// A point on the box's far edge is moved half a pixel inside it, since
/// that edge belongs to the next box. JSON: `{status, …}`.
pub const GEOMETRY: &str = "function (points, border, frac, place) {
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
pub const FRAME: &str = "function () {
    HELPERS;
    if (!this.isConnected) return 'null';
    return JSON.stringify(frameOf(this));
}";

/// What the scripts above share; [`script`] puts it in for `HELPERS;`.
///
/// - `slotOf`, `parentOf`, `rootOf`: an element's `assignedSlot`,
///   `parentElement` and `getRootNode()`, whatever controls a form has.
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
pub const HELPERS: &str = "
    const describe = (n) => {
        let d = n.localName || n.nodeName.toLowerCase();
        if (n.id) d += '#' + n.id;
        for (const c of Array.from(n.classList || []).slice(0, 2)) d += '.' + c;
        return d.slice(0, 80);
    };
    // Through the prototypes: a form answers `form.parentElement` with its
    // control of that name, and a walk up would go round in it for ever.
    const getter = (of, name) => {
        const { get } = Object.getOwnPropertyDescriptor(of.prototype, name);
        return (n) => get.call(n);
    };
    const slotOf = getter(Element, 'assignedSlot');
    const parentOf = getter(Node, 'parentElement');
    const rootOf = (n) => Node.prototype.getRootNode.call(n);
    const up = (n) => {
        const above = slotOf(n) ?? parentOf(n);
        if (above) return above;
        const root = rootOf(n);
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
        const root = rootOf(el);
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
pub fn script(body: &str) -> String {
    body.replace("HELPERS;", HELPERS)
}

/// Longest step a drag takes between two pointer moves, in CSS pixels.
pub const DRAG_STEP: f64 = 8.0;
/// How often the pointer follows an element that moves as the pointer
/// arrives (a hover style) before the call gives up.
pub const SETTLE_TRIES: usize = 3;
/// Most moves a drag sends, so a long path cannot keep a tab busy.
pub const MAX_DRAG_MOVES: usize = 1024;

#[derive(Debug, Clone, Deserialize)]
pub struct Answer {
    pub status: String,
    #[serde(default)]
    pub points: Vec<[f64; 2]>,
    #[serde(default)]
    pub frame: Option<Frame>,
    #[serde(default)]
    pub by: Option<String>,
    #[serde(default)]
    pub why: Option<String>,
}

/// A refusal of a point in `r`, naming the `input` path it would have
/// taken (`cdp`, `native`).
pub fn refused(r: &str, refusal: Refusal, detail: String, input: &str) -> EngineError {
    EngineError::PointRefused(r.to_owned(), refusal, format!("{detail} (input: {input})"))
}

/// Maps a script's refusal to its error, naming the `input` path; `None`
/// when it went on.
pub fn answer_error(r: &str, a: &Answer, input: &str) -> Option<EngineError> {
    let by = || a.by.clone().unwrap_or_default();
    let refused = |refusal, detail| refused(r, refusal, detail, input);
    Some(match a.status.as_str() {
        "ok" => return None,
        "detached" => EngineError::StaleRef(r.to_owned()),
        "in_frame" => refused(Refusal::InFrame, "the element is inside a frame".into()),
        "transformed" => refused(
            Refusal::Transformed,
            format!("{} is rotated, skewed, scaled or in 3D", by()),
        ),
        "outside" => refused(
            Refusal::OutsideBox,
            a.why.clone().unwrap_or_else(|| "outside the box".into()),
        ),
        "covered" => refused(Refusal::Covered, format!("{} covers the point", by())),
        other => EngineError::Engine(format!("pointer check answered {other}")),
    })
}

/// The moves along `path`, ending on each of its points in turn, no step
/// longer than [`DRAG_STEP`] unless that would pass [`MAX_DRAG_MOVES`]: then
/// each segment gets its share, and every point of the path is still on it.
/// The first point is left out (the press happens there).
pub fn interpolate(path: &[[f64; 2]]) -> Vec<[f64; 2]> {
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
            // More segments than moves allowed leaves no spare to share.
            1 + (wanted - 1) * spare / (total - segments).max(1)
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
#[derive(Debug, Clone, Deserialize)]
pub struct Frame {
    pub rect: [f64; 4],
    pub style: String,
}

impl Frame {
    /// A fingerprint of the frame's shape, not its place: the tab, the
    /// ref, the page revision, the box's size, and the element's own
    /// borders, padding and client box. Scrolling or moving the element,
    /// by layout or by a translation, keeps it; resizing it does not. A
    /// transform that turns or scales it is refused as `transformed` on
    /// its own. FNV-1a, so that it stays the same across builds.
    pub fn observation(&self, target: &str, r: &str, revision: u64) -> u64 {
        let [_, _, width, height] = self.rect;
        let own = self.style.split('|').next().unwrap_or_default();
        let text = format!("{target}|{r}|{revision}|{width:.2}|{height:.2}|{own}");
        text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, b| {
            (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    pub fn changed_from(&self, earlier: &Frame) -> bool {
        self.style != earlier.style
            || self
                .rect
                .iter()
                .zip(earlier.rect)
                .any(|(a, b)| (a - b).abs() > 0.5)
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
    fn a_path_of_more_short_segments_than_moves_allowed_does_not_panic() {
        let path: Vec<[f64; 2]> = (0..=MAX_DRAG_MOVES + 1).map(|i| [i as f64, 0.0]).collect();
        let moves = interpolate(&path);
        assert_eq!(moves.len(), path.len() - 1, "one move per segment");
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
        assert!(answer_error("e1", &answer("ok"), "cdp").is_none());
        assert!(matches!(
            answer_error("e1", &answer("detached"), "cdp"),
            Some(EngineError::StaleRef(_))
        ));
        match answer_error("e1", &answer("covered"), "cdp") {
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
                answer_error("e1", &answer(status), "cdp"),
                Some(EngineError::PointRefused(_, k, _)) if k == kind
            ));
        }
    }
}
