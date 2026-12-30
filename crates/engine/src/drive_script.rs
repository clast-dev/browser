//! Page scripts behind a person's input ([`crate::DriveInput`]), for the
//! engines that run them in an isolated world.

/// Called in an isolated world with an element and the payload: sends the
/// element a cancelable `paste` event that carries it as `text/plain`.
/// `insert` unless the page cancelled it.
pub const SEND_PASTE: &str = "(target, text) => {
    const view = target.ownerDocument.defaultView;
    const clipboardData = new view.DataTransfer();
    clipboardData.setData('text/plain', text);
    const event = new view.ClipboardEvent('paste', {
        clipboardData, bubbles: true, cancelable: true, composed: true,
    });
    return target.dispatchEvent(event) ? 'insert' : 'cancelled';
}";

/// Called in an isolated world with the payload and [`SEND_PASTE`]: sends it
/// to the focused element, inside open shadow roots and same-origin frames
/// too. A focused cross-origin frame, which this world cannot
/// reach, gets no event: dispatched on its frame element, the payload
/// would reach the parent document, a different origin. The text is still
/// inserted where the focus is.
pub const PASTE_EVENT: &str = "(text, send) => {
    let doc = document;
    let target = doc.activeElement ?? doc.body ?? doc.documentElement;
    for (;;) {
        if (target.shadowRoot?.activeElement) {
            target = target.shadowRoot.activeElement;
        } else if (target.tagName === 'IFRAME' || target.tagName === 'FRAME') {
            if (!target.contentDocument) return 'insert';
            doc = target.contentDocument;
            target = doc.activeElement ?? doc.body ?? doc.documentElement;
        } else {
            break;
        }
    }
    return send(target, text);
}";

/// The CSS cursor under a point, as a browser would show it, called with
/// the point: the page's own keyword (the last of a `cursor` list, which
/// ends in one), and for `auto` what the browser picks, a text cursor
/// over an editable field or text, the arrow otherwise. A link's computed
/// cursor is already `pointer`, from the user agent style. The point is
/// followed into open shadow roots and same-origin frames, to the element
/// under it rather than their host. Runs in the isolated world: the page's
/// scripts cannot see or answer it.
pub const CURSOR_AT: &str = "((x, y) => {
    let doc = document;
    let el = doc.elementFromPoint(x, y);
    const roots = [];
    const style = (of) => of.ownerDocument.defaultView.getComputedStyle(of);
    for (let depth = 0; el && depth < 32; depth++) {
        const inner = el.shadowRoot?.elementFromPoint(x, y);
        if (inner && inner !== el) {
            roots.push(el.shadowRoot);
            el = inner;
            continue;
        }
        const frame = el.contentDocument;
        if (!frame?.documentElement) break;
        // The frame's own viewport starts inside its border and padding;
        // over those the cursor is the frame element's. A scale on the
        // frame or its ancestors shows as its box against its layout size
        // (a rotation is not followed).
        const box = el.getBoundingClientRect();
        const pad = style(el);
        const sx = el.offsetWidth ? box.width / el.offsetWidth : 1;
        const sy = el.offsetHeight ? box.height / el.offsetHeight : 1;
        const inX = (x - box.left) / sx - el.clientLeft - parseFloat(pad.paddingLeft);
        const inY = (y - box.top) / sy - el.clientTop - parseFloat(pad.paddingTop);
        const view = frame.defaultView;
        if (inX < 0 || inY < 0 || inX >= view.innerWidth || inY >= view.innerHeight) break;
        [x, y] = [inX, inY];
        doc = frame;
        roots.length = 0;
        el = doc.elementFromPoint(x, y);
    }
    if (!el) return 'default';
    const list = style(el).cursor.split(',');
    const set = list[list.length - 1].trim();
    if (set !== 'auto') return set;
    if (el.isContentEditable) return 'text';
    // By name: an element of another frame is not this window's instance.
    if (el.localName === 'textarea') return 'text';
    if (el.localName === 'input') {
        const textual = ['', 'text', 'search', 'url', 'tel', 'email', 'password', 'number'];
        return textual.includes(el.type) ? 'text' : 'default';
    }
    if (style(el).userSelect === 'none') return 'default';
    const at = doc.caretPositionFromPoint?.(x, y, { shadowRoots: roots });
    const node = at?.offsetNode;
    if (node?.nodeType !== Node.TEXT_NODE || !node.length) return 'default';
    const range = doc.createRange();
    for (const [from, to] of [[at.offset, Math.min(at.offset + 1, node.length)], [Math.max(at.offset - 1, 0), at.offset]]) {
        range.setStart(node, from);
        range.setEnd(node, to);
        for (const r of range.getClientRects()) {
            if (x >= r.left && x <= r.right && y >= r.top && y <= r.bottom) return 'text';
        }
    }
    return 'default';
})";

/// Called in an isolated world for a person's copy or cut (#14), with
/// whether it cuts: `[text, deletable]`. The focused element first gets a
/// cancelable `copy` or `cut` event, as in a browser; a page that cancels
/// it (an editor keeping its own selection) copies the `text/plain` it set
/// and deletes nothing. Otherwise the text is the selected part of the
/// focused field's value or else its document's selection, and
/// `deletable` whether that selection is in an editable place a cut may
/// delete. Focus is followed into open shadow roots and same-origin
/// frames; a focused cross-origin frame, which this world cannot reach,
/// gets no event and copies nothing rather than the parent's selection. A
/// password field gets no event and copies nothing, as in a browser. A
/// handler that opens a dialog blocks this call: the copy ends with
/// [`EngineError::DialogOpened`] and its text is not recovered.
pub const COPY_SELECTION: &str = "(cut) => {
    let doc = document;
    let focus = doc.activeElement;
    for (;;) {
        if (focus?.shadowRoot?.activeElement) {
            focus = focus.shadowRoot.activeElement;
        } else if (focus?.tagName === 'IFRAME' || focus?.tagName === 'FRAME') {
            if (!focus.contentDocument) return ['', false];
            doc = focus.contentDocument;
            focus = doc.activeElement;
        } else {
            break;
        }
    }
    const view = doc.defaultView;
    const field = focus instanceof view.HTMLTextAreaElement || focus instanceof view.HTMLInputElement;
    if (field && focus.type === 'password') return ['', false];
    const target = focus ?? doc.body ?? doc.documentElement;
    const clipboardData = new view.DataTransfer();
    const event = new view.ClipboardEvent(cut ? 'cut' : 'copy', {
        clipboardData, bubbles: true, cancelable: true, composed: true,
    });
    if (!target.dispatchEvent(event)) return [clipboardData.getData('text/plain'), false];
    if (field) {
        const editable = !focus.readOnly && !focus.disabled;
        // Email and number fields have no selection API; Chromium's
        // selection string still holds what is selected in them.
        const text = focus.selectionStart === null
            ? String(doc.getSelection())
            : focus.value.slice(focus.selectionStart, focus.selectionEnd);
        return [text, editable];
    }
    return [String(doc.getSelection()), !!focus?.isContentEditable];
}";
