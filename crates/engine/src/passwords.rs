//! The values a tab's password fields held, kept in memory so that replies
//! about the tab's traffic can hide them. [`WATCH`] runs in an isolated
//! world of every document and reports through [`BINDING`], which the page's
//! own scripts cannot reach.

use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;

/// The isolated world [`WATCH`] runs in; the binding exists only there.
pub const WORLD: &str = "clast-passwords";
pub const BINDING: &str = "clastPassword";

/// Values kept per tab, and their bytes together; the oldest go first.
const MAX_VALUES: usize = 256;
const MAX_BYTES: usize = 1 << 20;

/// Reports `[field, value, settled]`: each edit of a password field, and
/// every password field's value when the page may be about to send it. A
/// field that was a password field once counts after the page shows it as
/// text. Registered first at the window, so no page listener stops it. Fields
/// in open shadow roots, which no selector reaches, take a walk of the page.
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
        const roots = [document];
        for (const root of roots) {
            for (const el of root.querySelectorAll('input[type=password i]')) note(el, true);
            const walk = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
            while (walk.nextNode()) {
                const inner = walk.currentNode.shadowRoot;
                // A form's control can have the name.
                if (inner && inner instanceof ShadowRoot) roots.push(inner);
            }
        }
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

/// Stands for `values`, in order, where they must not be told: another one
/// says that they changed. Keyed, so that no value can be guessed from it, and
/// the same only within this process.
pub fn token(values: &[String]) -> String {
    static KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    format!("{:016x}", KEY.hash_one(values))
}

#[derive(Clone, Default)]
pub struct Passwords(Vec<Held>);

#[derive(Clone)]
struct Held {
    field: String,
    value: String,
    /// The page may have sent it: a later edit does not replace it.
    settled: bool,
}

impl Passwords {
    /// Takes what [`WATCH`] sent through [`BINDING`].
    pub fn record(&mut self, report: &str) {
        let Ok((field, value, settled)) = crate::from_page_json::<(String, String, bool)>(report)
        else {
            return;
        };
        // Seen before its field reports it: the entry becomes the field's, and
        // the page may have used it.
        let held = self.0.len();
        self.0.retain(|h| !h.field.is_empty() || h.value != value);
        let settled = settled || self.0.len() < held;
        let last = self.0.iter_mut().rev().find(|h| h.field == field);
        // The service finds a value's starts by itself.
        match last {
            Some(h) if !h.settled && value.starts_with(&h.value) => {
                h.value = value;
                h.settled = settled;
            }
            _ => self.0.push(Held {
                field,
                value,
                settled,
            }),
        }
        self.trim();
    }

    /// Takes what fields hold that [`WATCH`] did not report: nobody touched them
    /// yet.
    pub fn seen(&mut self, values: Vec<String>) {
        for value in values {
            if !self.0.iter().any(|h| h.value == value) {
                self.0.push(Held {
                    field: String::new(),
                    value,
                    settled: true,
                });
            }
        }
        self.trim();
    }

    /// Puts back what the tab's fields held before it was loaded again.
    pub fn restore(&mut self, earlier: Self) {
        self.0.splice(0..0, earlier.0);
        self.trim();
    }

    fn trim(&mut self) {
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
            p.record(&json!([field, value, settled]).to_string());
            p.values()
        };
        report("f1", "h", false);
        report("f1", "hunter", false);
        assert_eq!(report("f1", "hunter", true), ["hunter"]);
        assert_eq!(report("f1", "hunter2", false), ["hunter", "hunter2"]);
        // Another field with the same start does not extend the first one.
        assert_eq!(report("f2", "hunter23", false).len(), 3);
        for i in 0..MAX_VALUES {
            report("f3", &format!("{i}-value"), true);
        }
        assert_eq!(p.values().len(), MAX_VALUES);
        p.record("garbled");
        assert_eq!(p.values().len(), MAX_VALUES);
        let mut seen = Passwords::default();
        seen.record(&json!(["f1", "typed", true]).to_string());
        seen.seen(vec!["typed".into(), "filled".into()]);
        seen.record(&json!(["f1", "type", false]).to_string());
        seen.record(&json!(["f2", "filled", true]).to_string());
        assert_eq!(seen.values(), ["filled", "type", "typed"]);
        assert_eq!(seen.0.len(), 3);
        // Typing on in such a field keeps what it came with.
        seen.seen(vec!["came".into()]);
        seen.record(&json!(["f3", "came", false]).to_string());
        seen.record(&json!(["f3", "came1", false]).to_string());
        assert_eq!(seen.values(), ["came", "came1", "filled", "type", "typed"]);
        // After a reload the newer values stay when there are too many.
        let mut reloaded = Passwords::default();
        reloaded.record(&json!(["g1", "typed-later", true]).to_string());
        reloaded.restore(p);
        let values = reloaded.values();
        assert_eq!(values.len(), MAX_VALUES);
        assert!(values.contains(&"typed-later".to_owned()));
        assert!(!values.contains(&"0-value".to_owned()));
    }
}
