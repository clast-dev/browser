//! Popups in a driven tab (#15). Chromium draws a `<select>`'s menu in no
//! frame and a date or color picker in no screencast frame, so a person
//! watching would press into a control that opened out of sight. Before a
//! press, [`ARM`] has the isolated world keep those popups closed, as a
//! page that prevents the default does: a `<select>`'s menu and a color
//! picker are then answered as a [`Popup`] ([`TAKE`]) for the shell to
//! show, and [`PICK`] applies the person's choice. Date and time pickers
//! stay closed and their fields take typed digits ([`TEMPORAL_FOCUS`]).

use clast_browser_engine::{Bounds, Popup, PopupOption};
use serde_json::Value;

/// Evaluated in the isolated world before a press: installs, once per
/// document, listeners that keep popups closed, and forgets the popup of
/// the press before. A listener runs on the event's target after the
/// page's own: a page that prevents the default (a custom dropdown) keeps
/// its behavior, and only trusted events, a person's, count. A `<select>`
/// keeps its menu closed on `mousedown`, where Chromium opens it, and takes
/// the focus the default would have given it, and on the arrow keys that
/// open it on a Mac; a listbox (`multiple` or `size` over 1) and a
/// customizable select draw in the page and are left alone. A color input
/// keeps its picker closed on `click`, as a date or time input does.
pub(crate) const ARM: &str = "(() => {
    const state = globalThis.clastPopup ??= (() => {
        const state = { pending: null, open: null };
        const temporal = ['date', 'time', 'datetime-local', 'month', 'week'];
        const onTarget = (type, handle) => window.addEventListener(type, (event) => {
            if (!event.isTrusted) return;
            const target = event.composedPath()[0];
            if (!(target instanceof Element)) return;
            target.addEventListener(type, (later) => {
                if (later === event && !event.defaultPrevented) handle(target, event);
            }, { once: true });
        }, true);
        const menu = (el) => el instanceof HTMLSelectElement && !el.multiple && el.size <= 1
            && !el.matches(':disabled') && getComputedStyle(el).appearance !== 'base-select';
        onTarget('mousedown', (el, event) => {
            if (event.button !== 0 || !menu(el)) return;
            event.preventDefault();
            el.focus();
            state.pending = { el, kind: 'select' };
        });
        onTarget('keydown', (el, event) => {
            if (!['ArrowDown', 'ArrowUp'].includes(event.key) || !menu(el)) return;
            event.preventDefault();
            state.pending = { el, kind: 'select' };
        });
        onTarget('click', (el, event) => {
            if (!(el instanceof HTMLInputElement)) return;
            if (el.type === 'color') {
                event.preventDefault();
                state.pending = { el, kind: 'color' };
            } else if (temporal.includes(el.type)) {
                event.preventDefault();
            }
        });
        return state;
    })();
    state.pending = null;
    state.open = null;
})()";

/// Evaluated in the isolated world after a press or release: the popup it
/// kept closed, which [`PICK`] then applies to, or `null`.
pub(crate) const TAKE: &str = "(() => {
    const state = globalThis.clastPopup;
    const popup = state?.pending;
    if (!popup) return null;
    state.pending = null;
    state.open = popup;
    const { el, kind } = popup;
    const r = el.getBoundingClientRect();
    const bounds = { x: r.x, y: r.y, width: r.width, height: r.height };
    if (kind === 'color') return { kind, bounds, value: el.value };
    const options = Array.from(el.options, (o) => {
        const group = o.parentElement instanceof HTMLOptGroupElement ? o.parentElement : null;
        return {
            label: o.label,
            value: o.value,
            disabled: o.disabled || !!group?.disabled,
            group: group ? group.label : null,
        };
    });
    return { kind, bounds, options, selected: el.selectedIndex < 0 ? null : el.selectedIndex };
})()";

/// Called in the isolated world with the popup's kind and the person's
/// pick, an option index or a color: sets it as a person's choice does,
/// sending `input` and `change` when it changes the value. A menu chooses
/// once; a color picker takes colors until the next press. Answers `''`,
/// or why nothing was set.
pub(crate) const PICK: &str = "((kind, wanted) => {
    const state = globalThis.clastPopup;
    const popup = state?.open;
    if (!popup || popup.kind !== kind) return 'none is open';
    const el = popup.el;
    if (!el.isConnected) return 'its element is gone';
    if (el.matches(':disabled')) return 'its element is disabled';
    if (kind === 'select') {
        state.open = null;
        const option = el.options[wanted];
        if (!option) return 'it has no option ' + wanted;
        const group = option.parentElement;
        if (option.disabled || (group instanceof HTMLOptGroupElement && group.disabled)) {
            return 'option ' + wanted + ' is disabled';
        }
        if (el.selectedIndex === wanted) return '';
        el.selectedIndex = wanted;
    } else {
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
pub(crate) const TEMPORAL_FOCUS: &str = "(() => {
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

/// The popup [`TAKE`] answered, `None` for `null` or a shape it never
/// answers.
pub(crate) fn parse(value: &Value) -> Option<Popup> {
    let number = |key: &str| value.pointer(&format!("/bounds/{key}"))?.as_f64();
    let bounds = Bounds {
        x: number("x")?,
        y: number("y")?,
        width: number("width")?,
        height: number("height")?,
    };
    match value.get("kind")?.as_str()? {
        "color" => Some(Popup::Color {
            bounds,
            value: value.get("value")?.as_str()?.to_owned(),
        }),
        "select" => {
            let options = value.get("options")?.as_array()?;
            let options = options
                .iter()
                .map(|o| {
                    Some(PopupOption {
                        label: o.get("label")?.as_str()?.to_owned(),
                        value: o.get("value")?.as_str()?.to_owned(),
                        disabled: o.get("disabled")?.as_bool()?,
                        group: o.get("group").and_then(Value::as_str).map(str::to_owned),
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            let selected = value
                .get("selected")
                .and_then(Value::as_u64)
                .and_then(|i| u32::try_from(i).ok());
            Some(Popup::Select {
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
            "bounds": { "x": 20, "y": 100.5, "width": 200, "height": 30 },
            "options": [
                { "label": "One", "value": "1", "disabled": false, "group": null },
                { "label": "Two", "value": "2", "disabled": true, "group": "More" },
            ],
            "selected": 1,
        });
        let Some(Popup::Select {
            bounds,
            options,
            selected,
        }) = parse(&taken)
        else {
            panic!("a menu");
        };
        assert_eq!((bounds.y, bounds.width), (100.5, 200.0));
        assert_eq!(selected, Some(1));
        assert_eq!(options[0].group, None);
        assert!(!options[0].disabled);
        assert_eq!(options[1].group.as_deref(), Some("More"));
        assert!(options[1].disabled);
    }

    #[test]
    fn nothing_taken_or_an_unknown_shape_is_no_popup() {
        assert_eq!(parse(&Value::Null), None);
        let bounds = json!({ "x": 0, "y": 0, "width": 1, "height": 1 });
        assert_eq!(parse(&json!({ "kind": "date", "bounds": bounds })), None);
        let color = parse(&json!({ "kind": "color", "bounds": bounds, "value": "#00ff00" }));
        assert!(matches!(color, Some(Popup::Color { value, .. }) if value == "#00ff00"));
        let empty =
            parse(&json!({ "kind": "select", "bounds": bounds, "options": [], "selected": null }));
        assert!(matches!(empty, Some(Popup::Select { selected: None, .. })));
    }
}
