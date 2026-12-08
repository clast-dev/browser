//! The values a tab's password fields held, kept in memory so that replies
//! about the tab's traffic can hide them. [`WATCH`] runs in an isolated
//! world of every document and reports through [`BINDING`], which the page's
//! own scripts cannot reach. The pipe reader takes the reports off the event
//! stream, so they are never buffered for a subscriber or lost to a lag.

use serde_json::Value;

/// The isolated world [`WATCH`] runs in; the binding exists only there.
pub const WORLD: &str = "clast-passwords";
pub const BINDING: &str = "clastPassword";

/// Values kept per tab, and their bytes together; the oldest go first.
const MAX_VALUES: usize = 256;
const MAX_BYTES: usize = 1 << 20;

/// Reports `[field, value, settled]`: each edit of a password field, and
/// every password field's value when the page may be about to send it. A
/// field that was a password field once counts after the page shows it as
/// text. Registered first at the window, so no page listener stops it.
pub const WATCH: &str = "(() => {
    const doc = crypto.getRandomValues(new Uint32Array(2)).join('-');
    const fields = new Map();
    let next = 0;
    const note = (el, settled) => {
        let field = fields.get(el);
        if (!field) {
            if (!(el instanceof HTMLInputElement) || el.type !== 'password') return;
            fields.set(el, field = { id: `${doc}:${next++}`, value: '', settled: true });
        }
        const value = el.value.slice(0, 65536);
        if (!value || (value === field.value && (field.settled || !settled))) return;
        Object.assign(field, { value, settled });
        clastPassword(JSON.stringify([field.id, value, settled]));
    };
    const settle = () => {
        for (const el of document.querySelectorAll('input[type=password i]')) note(el, true);
        for (const el of [...fields.keys()]) {
            note(el, true);
            if (!el.isConnected) fields.delete(el);
        }
    };
    const target = (e) => e.composedPath()[0];
    for (const type of ['focusin', 'input']) {
        addEventListener(type, (e) => note(target(e), false), true);
    }
    for (const type of ['change', 'focusout', 'pointerdown', 'click', 'submit', 'pagehide']) {
        addEventListener(type, settle, true);
    }
    addEventListener('keydown', (e) => { if (e.key === 'Enter') settle(); }, true);
})()";

/// Whether a `Runtime.bindingCalled` event is a [`WATCH`] report.
pub fn is_report(params: &Value) -> bool {
    params.get("name").and_then(Value::as_str) == Some(BINDING)
}

#[derive(Default)]
pub struct Passwords(Vec<Held>);

struct Held {
    field: String,
    value: String,
    /// The page may have sent it: a later edit does not replace it.
    settled: bool,
}

impl Passwords {
    pub fn record(&mut self, params: &Value) {
        let payload = params.get("payload").and_then(Value::as_str);
        let Some((field, value, settled)) = payload
            .and_then(|p| clast_browser_engine::from_page_json::<(String, String, bool)>(p).ok())
        else {
            return;
        };
        let last = self.0.iter_mut().rev().find(|h| h.field == field);
        // The service finds a longer value's starts by itself, but takes
        // those of 1 to 3 letters only where the field held them.
        let long = |v: &str| v.chars().nth(3).is_some();
        match last {
            Some(h) if !h.settled && value.starts_with(&h.value) && long(&h.value) => {
                h.value = value;
                h.settled = settled;
            }
            _ => self.0.push(Held {
                field,
                value,
                settled,
            }),
        }
        let mut bytes: usize = self.0.iter().map(|h| h.value.len()).sum();
        while self.0.len() > MAX_VALUES || (bytes > MAX_BYTES && self.0.len() > 1) {
            bytes -= self.0.remove(0).value.len();
        }
    }

    pub fn values(&self) -> Vec<String> {
        let mut values: Vec<_> = self.0.iter().map(|h| h.value.clone()).collect();
        values.sort();
        values.dedup();
        values
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typing_keeps_one_value_and_a_settled_one_stays() {
        let mut p = Passwords::default();
        let mut report = |field: &str, value: &str, settled: bool| {
            let payload = json!([field, value, settled]).to_string();
            p.record(&json!({"name": BINDING, "payload": payload}));
            p.values()
        };
        report("f1", "h", false);
        report("f1", "hunt", false);
        report("f1", "hunter", false);
        assert_eq!(report("f1", "hunter", true), ["h", "hunter"]);
        assert_eq!(report("f1", "hunter2", false), ["h", "hunter", "hunter2"]);
        // Another field with the same start does not extend the first one.
        assert_eq!(report("f2", "hunter23", false).len(), 4);
        for i in 0..MAX_VALUES {
            report("f3", &format!("{i}-value"), true);
        }
        assert_eq!(p.values().len(), MAX_VALUES);
        p.record(&json!({"name": BINDING, "payload": "garbled"}));
        assert_eq!(p.values().len(), MAX_VALUES);
    }
}
