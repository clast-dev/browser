//! The values a tab's password fields held, kept in memory so that replies
//! about the tab's traffic can hide them. [`WATCH`] runs in an isolated
//! world of every document and reports through [`BINDING`], which the page's
//! own scripts cannot reach.

use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;

/// The isolated world [`WATCH`] runs in; the binding exists only there.
pub const WORLD: &str = "clast-passwords";
pub const BINDING: &str = "clastPassword";

/// Values kept per tab, and their bytes together; the oldest go first. A page
/// can come with any number, so half of them are for those that were typed.
const MAX_VALUES: usize = 256;
const MAX_BYTES: usize = 1 << 20;

/// Reports `[field, value, settled]`: each edit of a password field, and
/// every password field's value when it comes to the page and when the page may
/// be about to send it. A field that was a password field once counts after the
/// page shows it as text. Registered first at the window, so no page listener
/// stops it. `focus` comes before `focusin`, and a handler of the field can show
/// it as text; a WebKit page that is not active gets `focusin` alone. Fields in
/// open shadow roots, which no selector reaches, take a walk of the page. No
/// event tells of a value that a script sets, so a change of the page's
/// elements has the known fields looked at.
pub const WATCH: &str = "(() => {
    const doc = crypto.getRandomValues(new Uint32Array(2)).join('-');
    // A form's control can have the name of a property, and an element that came
    // from another frame is no instance of this one's types.
    const getter = (type, name) => {
        const { get } = Object.getOwnPropertyDescriptor(type.prototype, name);
        return (node) => get.call(node);
    };
    const kindOf = getter(Node, 'nodeType');
    const shadowOf = getter(Element, 'shadowRoot');
    // What a field last reported, also for one that is out of the page and may
    // come back. `live` has those to look at.
    const known = new WeakMap();
    const live = new Set();
    let next = 0;
    const cut = (value) => value.slice(0, 65536);
    const tell = (id, value, settled) => clastPassword(JSON.stringify([id, value, settled]));
    // Without `settled`, for a value that no edit told of: the page's own, but
    // for a field that the person is typing in.
    const note = (el, settled, was) => {
        let field = known.get(el);
        if (!field) {
            const input = el.localName === 'input' && el.namespaceURI === 'http://www.w3.org/1999/xhtml';
            if (!input || (!was && el.type !== 'password')) return;
            known.set(el, field = { id: `${doc}:${next++}`, value: '', settled: true });
            // What it came with, which a script can have taken out already.
            const came = cut(el.defaultValue);
            if (came && came !== cut(el.value)) tell(field.id, came, true);
        }
        live.add(el);
        settled ??= field.settled;
        const value = cut(el.value);
        // Emptied: what comes next is no more of what was typed.
        if (!value) Object.assign(field, { value, settled: true });
        if (!value || (value === field.value && (field.settled || !settled))) return;
        Object.assign(field, { value, settled });
        tell(field.id, value, settled);
    };
    const check = (settled) => {
        for (const el of live) {
            note(el, settled);
            if (!el.isConnected || el.ownerDocument !== document) live.delete(el);
        }
    };
    // A page with many fields that changes all the time has them looked at once
    // for a run of changes.
    let checking;
    const checkSoon = () => {
        if (live.size <= 64) check();
        else checking ??= setTimeout(() => { checking = undefined; check(); }, 50);
    };
    const walk = (roots) => {
        for (const root of roots) {
            const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
            for (let el = kindOf(root) === 1 ? root : walker.nextNode(); el; el = walker.nextNode()) {
                note(el);
                const inner = shadowOf(el);
                if (inner) {
                    follow(inner);
                    roots.add(inner);
                }
            }
        }
    };
    const arrive = () => { walk(new Set([document])); check(); };
    const settle = () => { walk(new Set([document])); check(true); };
    const target = (e) => e.composedPath()[0];
    const found = (e) => note(target(e));
    // A field that is not known yet was made just now, and a script filled it.
    const typed = (e) => note(target(e), known.has(target(e)) ? false : undefined);
    const enter = (e) => { if (e.key === 'Enter') settle(); };
    const listen = () => {
        for (const type of ['focus', 'focusin']) addEventListener(type, found, true);
        addEventListener('input', typed, true);
        for (const type of ['DOMContentLoaded', 'pageshow']) addEventListener(type, arrive, true);
        for (const type of ['change', 'focusout', 'pointerdown', 'click', 'submit', 'pagehide']) {
            addEventListener(type, settle, true);
        }
        addEventListener('keydown', enter, true);
    };
    let html = document.documentElement;
    const changes = new MutationObserver((records) => {
        if (document.documentElement !== html) {
            // `document.open` took the listeners away.
            listen();
            if (html) arrive();
            html = document.documentElement;
        }
        // The parser's many: to read each added node takes longer than a search,
        // and `DOMContentLoaded` has the page walked.
        const search = document.readyState === 'loading' && records.length > 64;
        const added = new Set(search ? [] : records.flatMap((r) => [...r.addedNodes]));
        const roots = new Set();
        for (const record of records) {
            const { attributeName, removedNodes } = record;
            if (attributeName) {
                const was = attributeName === 'type' && /^password$/i.test(record.oldValue);
                note(record.target, undefined, was);
                continue;
            }
            if (removedNodes.length) for (const node of removedNodes) roots.add(node);
            // Else the walk of `target` gets there.
            if (!search && !added.has(record.target)) {
                for (const node of record.addedNodes) roots.add(node);
            }
        }
        if (search) {
            for (const el of document.querySelectorAll('input[type=password i]')) note(el);
        }
        for (const node of roots) if (kindOf(node) !== 1) roots.delete(node);
        walk(roots);
        checkSoon();
    });
    const follow = (root) => changes.observe(root, {
        subtree: true, childList: true, characterData: true,
        attributeFilter: ['type', 'value'], attributeOldValue: true,
    });
    listen();
    follow(document);
    arrive();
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
    /// An edit told of it, not only the page that came with it.
    typed: bool,
}

impl Passwords {
    /// Takes what [`WATCH`] sent through [`BINDING`].
    pub fn record(&mut self, report: &str) {
        let Ok((field, value, settled)) = crate::from_page_json::<(String, String, bool)>(report)
        else {
            return;
        };
        // Held already, of a field that nobody touched or of one that the page
        // made again: the entry becomes this field's, and the page may have used
        // it.
        let mut typed = !settled;
        let held = self.0.len();
        self.0.retain(|h| {
            let same = h.settled && h.value == value;
            typed |= same && h.typed;
            !same
        });
        let settled = settled || self.0.len() < held;
        let last = self.0.iter().rposition(|h| h.field == field);
        // The service finds a value's starts by itself.
        if let Some(at) = last
            && !self.0[at].settled
        {
            if value.starts_with(&self.0[at].value) {
                typed |= self.0.remove(at).typed;
            } else {
                // It was replaced, not typed on: it stays, whatever follows.
                self.0[at].settled = true;
            }
        }
        self.0.push(Held {
            field,
            value,
            settled,
            typed,
        });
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
                    typed: false,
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
            let came = || self.0.iter().filter(|h| !h.typed);
            let came_bytes: usize = came().map(|h| h.value.len()).sum();
            let typed = came().count() <= MAX_VALUES / 2 && came_bytes <= MAX_BYTES / 2;
            let oldest = self.0.iter().position(|h| h.typed == typed);
            bytes -= self.0.remove(oldest.unwrap_or(0)).value.len();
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
        // A page that makes a field again and again does not push others out.
        for i in 0..MAX_VALUES {
            seen.record(&json!([format!("again{i}"), "filled", true]).to_string());
        }
        assert_eq!(seen.values(), ["filled", "type", "typed"]);
        // One that is typed again is the newest then.
        seen.record(&json!(["typing", "fil", false]).to_string());
        seen.record(&json!(["later", "later", true]).to_string());
        seen.record(&json!(["typing", "filled", false]).to_string());
        assert_eq!(seen.0.last().unwrap().value, "filled");
        assert_eq!(seen.values(), ["filled", "later", "type", "typed"]);
        // One that another value replaced stays, also when the field goes back to
        // it and that value moved to another field.
        let mut back = Passwords::default();
        for (field, value, settled) in [
            ("a", "Sample55", false),
            ("a", "Other444", true),
            ("b", "Other444", true),
            ("a", "Sample55x", false),
        ] {
            back.record(&json!([field, value, settled]).to_string());
        }
        assert_eq!(back.values(), ["Other444", "Sample55", "Sample55x"]);
        // A page that comes with many does not push out what was typed, nor the
        // other way round.
        for (settled, mine) in [(true, "typed-in"), (false, "came-filled")] {
            let mut many = Passwords::default();
            many.record(&json!(["mine", mine, !settled]).to_string());
            many.record(&json!(["mine", mine, true]).to_string());
            for i in 0..=MAX_VALUES {
                many.record(&json!([format!("f{i}"), format!("{i}-value"), settled]).to_string());
            }
            assert_eq!(many.values().len(), MAX_VALUES);
            assert!(many.values().contains(&mine.to_owned()), "{mine}");
            // The same for few, but long ones, that are there first.
            let mut long = Passwords::default();
            for i in 0..=MAX_BYTES / 65536 {
                let value = format!("{i:02}{}", "x".repeat(65534));
                long.record(&json!([format!("f{i}"), value, settled]).to_string());
            }
            long.record(&json!(["mine", mine, !settled]).to_string());
            assert!(long.values().contains(&mine.to_owned()), "{mine}");
            let bytes: usize = long.values().iter().map(String::len).sum();
            assert!(bytes <= MAX_BYTES, "{bytes}");
        }
        // Typing on in such a field keeps what it came with.
        seen.seen(vec!["came".into()]);
        seen.record(&json!(["f3", "came", false]).to_string());
        seen.record(&json!(["f3", "came1", false]).to_string());
        assert_eq!(
            seen.values(),
            ["came", "came1", "filled", "later", "type", "typed"]
        );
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
