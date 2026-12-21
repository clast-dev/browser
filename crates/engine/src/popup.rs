//! Popups in a driven tab (#15). Chromium draws a `<select>`'s menu in no
//! frame and a date or color picker in no screencast frame, so a person
//! watching would press into a control that opened out of sight. For the
//! person's input from a client that shows popups itself, [`ARM`] has the
//! isolated world keep those popups closed, as a page that prevents the
//! default does: a `<select>`'s menu and a color picker are then answered
//! as a [`Popup`] ([`TAKE`]) for the shell to show, and [`PICK`] applies the
//! person's choice. Date and time pickers stay closed and their fields
//! take typed digits ([`TEMPORAL_FOCUS`]).

use std::sync::atomic::{AtomicU64, Ordering};

use crate::{Bounds, Popup, PopupOption};
use serde_json::Value;

/// A new popup id, unique in the process: a pick names the popup it is
/// for, so a late one never reaches a popup that opened after it.
pub fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Called in the isolated world with a popup id, `fresh` and a point right
/// before one input of the person's: until [`TAKE`] or [`DISARM`], the popups
/// that input would open stay closed, and one it keeps closed takes the id. A
/// fresh one (a press) forgets the popup of the press before.
///
/// It covers the document and the frames of its origin. When the input goes
/// to a frame of another origin, by its point or, for a key (`null`), the
/// focus, it answers where that frame's content starts, `[x, y]`, and
/// [`FRAME`] is the frame: the engine then arms that frame's document the
/// same way. Else it answers `null`.
///
/// The listener, installed once per document, sits on its window and moves
/// to the end of the window's listeners on each arming: it runs after the page's
/// own, delegated ones on an ancestor included, so a page that prevents the
/// default (a custom dropdown) keeps its behavior. A page that stops the
/// event's propagation before the window keeps Chromium's popup. Only
/// trusted events count. A `<select>` keeps its menu closed on `mousedown`,
/// where Chromium opens it, and takes the focus the default would have
/// given it, and on the [`MENU_KEYS`]; a listbox (`multiple`, or a `size`
/// over one) and a customizable select draw in the page and are left
/// alone. A color input keeps its picker closed on `click`, as a date or
/// time input does, and on Alt with an arrow too.
pub const ARM: &str = "((id, fresh, keys, at) => {
    const state = globalThis.clastPopup ??= (() => {
        const state = { armed: null, pending: null, open: null, frame: null };
        const temporal = ['date', 'time', 'datetime-local', 'month', 'week'];
        // Each document has its own element classes.
        const is = (el, kind) => el instanceof (el.ownerDocument?.defaultView?.[kind] ?? Window);
        const menu = (el) => is(el, 'HTMLSelectElement') && !el.multiple && el.size <= 1
            && !el.matches(':disabled') && getComputedStyle(el).appearance !== 'base-select';
        state.decide = (event) => {
            if (state.armed === null || !event.isTrusted || event.defaultPrevented) return;
            const el = event.composedPath()[0];
            const opens = event.type === 'mousedown'
                ? event.button === 0 && menu(el)
                : event.type === 'keydown'
                ? state.keys.includes(event.key) && menu(el)
                    || event.altKey && ['ArrowDown', 'ArrowUp'].includes(event.key)
                        && is(el, 'HTMLInputElement') && temporal.includes(el.type)
                : is(el, 'HTMLInputElement')
                    && (el.type === 'color' || temporal.includes(el.type));
            if (!opens) return;
            event.preventDefault();
            if (event.type === 'mousedown') el.focus();
            const select = is(el, 'HTMLSelectElement');
            if (select || el.type === 'color') {
                state.pending = { id: state.armed, el, kind: select ? 'select' : 'color' };
            }
        };
        state.note = () => { state.seen = true; };
        // Where a frame's content starts, in its parent's viewport.
        state.inside = (frame) => {
            const r = frame.getBoundingClientRect();
            const style = getComputedStyle(frame);
            return [
                r.x + frame.clientLeft + parseFloat(style.paddingLeft),
                r.y + frame.clientTop + parseFloat(style.paddingTop),
            ];
        };
        return state;
    })();
    const cover = (view) => {
        for (const type of ['mousedown', 'keydown', 'click']) {
            view.removeEventListener(type, state.decide);
            view.addEventListener(type, state.decide);
        }
        for (const type of ['mousedown', 'mouseup', 'keydown']) {
            view.addEventListener(type, state.note, true);
        }
        for (let i = 0; i < view.length; i++) {
            // One of another origin cannot be reached.
            try {
                if (view[i].document) cover(view[i]);
            } catch {}
        }
    };
    cover(window);
    state.armed = id;
    state.keys = keys;
    state.pending = null;
    state.frame = null;
    state.seen = false;
    if (fresh) state.open = null;
    let [doc, x, y] = [document, 0, 0];
    for (;;) {
        const hit = (root) => at ? root.elementFromPoint(at[0] - x, at[1] - y) : root.activeElement;
        let el = hit(doc);
        while (el?.shadowRoot && hit(el.shadowRoot) && hit(el.shadowRoot) !== el) {
            el = hit(el.shadowRoot);
        }
        if (!['IFRAME', 'FRAME'].includes(el?.tagName)) return null;
        const [left, top] = state.inside(el);
        [x, y] = [x + left, y + top];
        if (!el.contentDocument) {
            state.frame = el;
            return [x, y];
        }
        doc = el.contentDocument;
    }
})";

/// The frame of another origin the armed input goes to, after an [`ARM`]
/// that answered a place.
pub const FRAME: &str = "clastPopup.frame";

/// Whether the armed input has reached the document. An engine that hears of
/// an input's end before a frame in another process handled it waits for this.
pub const SEEN: &str = "clastPopup.seen";

/// The keys that open a focused select's menu: the engine arms [`ARM`] for
/// them, and the page listener keeps the menu closed on them. Chromium on a
/// Mac opens it on the arrows; elsewhere it opens it on Return
/// (`LayoutTheme::PopsMenuByReturnKey`), and the arrows step the value. The
/// arrows show the menu everywhere, as the person sees it on the Mac;
/// Return stays with the page on a Mac, where it can submit a form.
pub const MENU_KEYS: &[&str] = if cfg!(target_os = "macos") {
    &["ArrowDown", "ArrowUp"]
} else {
    &["ArrowDown", "ArrowUp", "Enter"]
};

/// The keys that activate a focused control with a click, which opens a
/// color input's picker on every platform: the engine arms [`ARM`] for
/// them as well, and its `click` listener keeps the picker closed.
pub const CLICK_KEYS: &[&str] = &["Enter", "Space"];

/// Evaluated in the isolated world when an input [`ARM`] armed for is
/// dropped before [`TAKE`]: popups open as the page has them again.
pub const DISARM: &str = "(() => {
    const state = globalThis.clastPopup;
    if (state) {
        state.armed = null;
        state.pending = null;
    }
})()";

/// Evaluated in the isolated world after the input [`ARM`] armed for:
/// disarms, and answers the popup that input kept closed, which [`PICK`]
/// then applies to, or `null`. Its place is in this document's viewport. A
/// menu lists the options a person can see,
/// each with its index among all of them.
pub const TAKE: &str = "(() => {
    const state = globalThis.clastPopup;
    if (!state) return null;
    state.armed = null;
    const popup = state.pending;
    state.pending = null;
    if (!popup) return null;
    const { id, el, kind } = popup;
    const r = el.getBoundingClientRect();
    const bounds = { x: r.x, y: r.y, width: r.width, height: r.height };
    for (let view = el.ownerDocument.defaultView; view !== window; view = view.parent) {
        const [x, y] = state.inside(view.frameElement);
        bounds.x += x;
        bounds.y += y;
    }
    if (kind === 'color') {
        state.open = popup;
        return { id, kind, bounds, value: el.value };
    }
    const hidden = (e) => e.hidden || getComputedStyle(e).display === 'none';
    const options = [];
    Array.from(el.options).forEach((o, index) => {
        const group = o.parentElement.tagName === 'OPTGROUP' ? o.parentElement : null;
        if (hidden(o) || (group && hidden(group))) return;
        options.push({
            index,
            label: o.label,
            value: o.value,
            disabled: o.disabled || !!group?.disabled,
            group: group ? group.label : null,
        });
    });
    state.open = { ...popup, options };
    return { id, kind, bounds, options, selected: el.selectedIndex < 0 ? null : el.selectedIndex };
})()";

/// Called in the isolated world with the popup's kind and id and the
/// person's pick, an option index or a color: sets it as a person's choice
/// does, sending `input` and `change` when it changes the value. Only the
/// popup open under that id takes it, while its element is still that kind
/// of control, and a menu only an option it showed, still with the same
/// label and value, visible and enabled. A menu chooses once; a color
/// picker takes colors until the next press. Answers `''`, or why nothing
/// was set.
pub const PICK: &str = "((kind, id, wanted) => {
    const state = globalThis.clastPopup;
    const popup = state?.open;
    if (!popup || popup.id !== id || popup.kind !== kind) return 'it is not open';
    const el = popup.el;
    if (!el.isConnected) return 'its element is gone';
    if (el.matches(':disabled')) return 'its element is disabled';
    if (kind === 'select') {
        state.open = null;
        if (el.multiple || el.size > 1) return 'its element is no menu now';
        const shown = popup.options.find((o) => o.index === wanted);
        if (!shown) return 'it showed no option ' + wanted;
        const option = el.options[wanted];
        if (!option || option.label !== shown.label || option.value !== shown.value) {
            return 'option ' + wanted + ' changed';
        }
        const group = option.parentElement.tagName === 'OPTGROUP' ? option.parentElement : null;
        const hidden = (e) => e.hidden || getComputedStyle(e).display === 'none';
        if (hidden(option) || (group && hidden(group))) {
            return 'option ' + wanted + ' is hidden';
        }
        if (shown.disabled || option.disabled || group?.disabled) {
            return 'option ' + wanted + ' is disabled';
        }
        if (el.selectedIndex === wanted) return '';
        el.selectedIndex = wanted;
    } else {
        if (el.type !== 'color') return 'its element is no color input now';
        if (el.value === wanted) return '';
        el.value = wanted;
    }
    el.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
    return '';
})";

/// Evaluated in the isolated world before a person's text: whether the
/// focus, followed into open shadow roots and same-origin frames, is a
/// date or time field. Such a field ignores inserted text and takes key
/// presses digit by digit, as from a keyboard.
pub const TEMPORAL_FOCUS: &str = "(() => {
    let focus = document.activeElement;
    for (;;) {
        if (focus?.shadowRoot?.activeElement) {
            focus = focus.shadowRoot.activeElement;
        } else if (focus?.contentDocument?.activeElement) {
            focus = focus.contentDocument.activeElement;
        } else {
            break;
        }
    }
    const view = focus?.ownerDocument?.defaultView;
    return !!view && focus instanceof view.HTMLInputElement
        && ['date', 'time', 'datetime-local', 'month', 'week'].includes(focus.type);
})()";

/// The popup [`TAKE`] answered in a document at `origin` in the tab's
/// viewport, `None` for `null` or a shape it never answers.
pub fn parse(value: &Value, origin: [f64; 2]) -> Option<Popup> {
    let number = |key: &str| value.pointer(&format!("/bounds/{key}"))?.as_f64();
    let bounds = Bounds {
        x: number("x")? + origin[0],
        y: number("y")? + origin[1],
        width: number("width")?,
        height: number("height")?,
    };
    let id = value.get("id")?.as_u64()?;
    let index = |v: &Value| u32::try_from(v.as_u64()?).ok();
    match value.get("kind")?.as_str()? {
        "color" => Some(Popup::Color {
            id,
            bounds,
            value: value.get("value")?.as_str()?.to_owned(),
        }),
        "select" => {
            let options = value.get("options")?.as_array()?;
            let options = options
                .iter()
                .map(|o| {
                    Some(PopupOption {
                        index: index(o.get("index")?)?,
                        label: o.get("label")?.as_str()?.to_owned(),
                        value: o.get("value")?.as_str()?.to_owned(),
                        disabled: o.get("disabled")?.as_bool()?,
                        group: o.get("group").and_then(Value::as_str).map(str::to_owned),
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            let selected = value.get("selected").and_then(index);
            Some(Popup::Select {
                id,
                bounds,
                options,
                selected,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_taken_menu_keeps_its_groups_disabled_options_and_choice() {
        let taken = json!({
            "kind": "select",
            "id": 4,
            "bounds": { "x": 20, "y": 100.5, "width": 200, "height": 30 },
            "options": [
                { "index": 0, "label": "One", "value": "1", "disabled": false, "group": null },
                { "index": 2, "label": "Two", "value": "2", "disabled": true, "group": "More" },
            ],
            "selected": 2,
        });
        let Some(Popup::Select {
            id,
            bounds,
            options,
            selected,
        }) = parse(&taken, [5.0, 7.0])
        else {
            panic!("a menu");
        };
        assert_eq!(id, 4);
        assert_eq!((bounds.x, bounds.y, bounds.width), (25.0, 107.5, 200.0));
        assert_eq!(selected, Some(2));
        assert_eq!(options[0].group, None);
        assert!(!options[0].disabled);
        assert_eq!(options[1].index, 2, "an option after a hidden one");
        assert_eq!(options[1].group.as_deref(), Some("More"));
        assert!(options[1].disabled);
    }

    #[test]
    fn nothing_taken_or_an_unknown_shape_is_no_popup() {
        assert_eq!(parse(&Value::Null, [0.0; 2]), None);
        let bounds = json!({ "x": 0, "y": 0, "width": 1, "height": 1 });
        let date = json!({ "kind": "date", "id": 1, "bounds": bounds });
        assert_eq!(parse(&date, [0.0; 2]), None);
        let color = json!({ "kind": "color", "id": 2, "bounds": bounds, "value": "#00ff00" });
        assert!(
            matches!(parse(&color, [0.0; 2]), Some(Popup::Color { id: 2, value, .. }) if value == "#00ff00")
        );
        let unnamed = json!({ "kind": "color", "bounds": bounds, "value": "#00ff00" });
        assert_eq!(parse(&unnamed, [0.0; 2]), None, "a popup without an id");
        let empty = json!({
            "kind": "select", "id": 3, "bounds": bounds, "options": [], "selected": null,
        });
        assert!(matches!(
            parse(&empty, [0.0; 2]),
            Some(Popup::Select { selected: None, .. })
        ));
    }
}
