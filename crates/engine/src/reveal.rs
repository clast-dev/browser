//! Making the whole of an element drawable for a screenshot without scrolling
//! the page (#795, #808), shared by the engines that can draw what lies
//! outside the view. What a scrolling part of the page cuts off they do not
//! draw, so only such parts move, until the screenshot is taken.

/// `reveal(node, slots, inline)` for a script in the isolated world, after
/// [`crate::geometry::HELPERS`]: draws what `content-visibility` skips and
/// scrolls the parts that cut the element off. `slots` maps a node to the slot
/// of a closed shadow root it is in. With `inline`, the page's `style`
/// attributes change instead of an animation: WebKit reads an animated
/// `content-visibility` back but still draws nothing. Answers whether the page
/// changed, which [`PUT_BACK`] undoes.
///
/// Calls go through the prototypes: a form answers `form.scrollBy` with its
/// control of that name.
const REVEAL: &str = "
    const rectOf = (n) => Element.prototype.getBoundingClientRect.call(n);
    const reveal = (node, slots, inline) => {
        const above = (n) => {
            const slot = slots.get(n);
            // The page can have moved either meanwhile.
            return slot?.assignedNodes().includes(n) ? slot : up(n);
        };
        const read = (n, name, of = Element) =>
            Object.getOwnPropertyDescriptor(of.prototype, name).get.call(n);
        const revealed = { moved: [], shown: [], styled: [] };
        // First: what follows can fail half way.
        globalThis.__clastRevealed = revealed;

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
            if (!inline) {
                const shown = Element.prototype.animate.call(n, [frame, frame], 1000);
                shown.pause();
                revealed.shown.push(shown);
            }
            // The page's own `!important` wins over an animation.
            const insisted = Object.entries(frame)
                .filter(([key, value]) => inline || s[key] !== value);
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
        const seen = rectOf(node);
        if (seen.top < 0 || seen.left < 0
            || seen.bottom > innerHeight || seen.right > innerWidth) {
            for (let n = node; n; n = above(n)) show(n);
            const shadow = read(node, 'shadowRoot');
            if (shadow) showInside(shadow);
            showInside(node);
        }

        // A point of the view as an offset from the corner inside `n`'s border, in
        // `n`'s own axes. Only the browser knows every way to turn a part; it
        // tells an event, of a type that no listener of the page waits for, and
        // in a shadow root only while the event is on its way. It leaves the zoom
        // in, and without a `view` the display's density.
        const inside = (n, clientX, clientY) => {
            const type = 'clast-measure';
            let at;
            // WebKit before Safari 18.4 has none.
            const zoom = 'currentCSSZoom' in n ? read(n, 'currentCSSZoom') : 1;
            const listen = (event) => { at = [event.offsetX / zoom, event.offsetY / zoom]; };
            EventTarget.prototype.addEventListener.call(n, type, listen, { once: true });
            const event = new PointerEvent(type, { clientX, clientY, view: window });
            EventTarget.prototype.dispatchEvent.call(n, event);
            return at;
        };
        // WebKit names no slot of a closed shadow root, but its timelines, from
        // Safari 26 on, name the part that scrolls a node wherever that is.
        const partAbove = (n) => {
            const part = inline && 'ViewTimeline' in window
                ? new ViewTimeline({ subject: n }).source : null;
            return part === document.documentElement ? null : part ?? above(n);
        };
        for (let part = partAbove(node); part; part = partAbove(part)) {
            if (part === document.scrollingElement || !(part instanceof HTMLElement)) continue;
            const [width, height] = [read(part, 'clientWidth'), read(part, 'clientHeight')];
            if (read(part, 'scrollWidth') <= width && read(part, 'scrollHeight') <= height) continue;
            const el = rectOf(node);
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
            const now = rectOf(node);
            if (now.left === el.left && now.top === el.top) {
                // A fixed element does not move with the part.
                scroll({ left, top });
                continue;
            }
            const [toLeft, toTop] = at();
            revealed.moved.push({ part, left: left - toLeft, top: top - toTop });
        }
        return Object.values(revealed).some((changes) => changes.length);
    };
";

/// `body` with [`crate::geometry::HELPERS`] and [`REVEAL`] in place of
/// `HELPERS;`.
pub fn script(body: &str) -> String {
    crate::geometry::script(&body.replacen("HELPERS;", &format!("HELPERS;{REVEAL}"), 1))
}

/// Undoes what `reveal` changed. By distance: where the person scrolled a
/// part meanwhile, that stays.
pub const PUT_BACK: &str =
    "for (const shown of globalThis.__clastRevealed?.shown ?? []) shown.cancel();
for (const { n, style, bare, set, text, during } of globalThis.__clastRevealed?.styled ?? []) {
    const edited = Element.prototype.getAttribute.call(n, 'style') !== during;
    // What the page set meanwhile stays.
    const now = set.map(({ name, value, was }) => {
        const is = [name, style.getPropertyValue(name), style.getPropertyPriority(name)];
        return { name, was, is, ours: is[1] === value && is[2] === 'important' };
    });
    const [ours, theirs] = [now.filter((one) => one.ours), now.filter((one) => !one.ours)];
    for (const { name } of ours) style.removeProperty(name);
    for (const { was } of ours) if (was[1]) style.setProperty(...was);
    // Then: putting `overflow` back also sets an axis that the page has changed.
    for (const { name, is } of theirs) {
        if (is[1]) style.setProperty(...is);
        else style.removeProperty(name);
    }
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
