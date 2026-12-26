// What names an element in an audit event (#967), the same on every engine.
//
// A function expression: `(element) => JSON string` of
// `{ label, text, test_id }`, each a short string or null:
// - `label`: its `aria-label`, else the text of the elements its
//   `aria-labelledby` names, else the text of its first `<label>` (a
//   `for` label or the label around it).
// - `text`: the start of its own text.
// - `test_id`: its `data-testid`, `data-test` or `data-cy`, in that order.
// - `cut`: whether a text it read was cut off, also in white space that then
//   collapsed: one of them can end inside a word.
//
// Page text is untrusted and page scripts can shadow DOM properties, so
// every read goes through the prototypes' own getters and methods, all work
// is bounded, and any exception answers all null.
/* eslint-disable-next-line @typescript-eslint/no-unused-expressions -- evaluated by the engine as an expression */
(element) => {
	const MAX_TEXT = 64;
	const none = { label: null, text: null, test_id: null };
	try {
		const attribute = (el, name) => Element.prototype.getAttribute.call(el, name);
		// The first `n` UTF-16 units, never ending in half a surrogate pair:
		// JSON with a lone surrogate does not decode on the Rust side.
		let cutOff = false;
		const head = (value, n) => {
			cutOff ||= value.length > n;
			const out = value.slice(0, n);
			return /[\uD800-\uDBFF]$/.test(out) ? out.slice(0, -1) : out;
		};
		// A lone surrogate the page put in a string becomes U+FFFD.
		const wellFormed = (value) =>
			value.replace(/[\uD800-\uDBFF][\uDC00-\uDFFF]|[\uD800-\uDFFF]/g, (unit) =>
				unit.length === 2 ? unit : '�'
			);
		const collapse = (value) =>
			wellFormed(head(value ?? '', 4 * MAX_TEXT)).replace(/\s+/g, ' ');
		const cut = (value) => head(collapse(value).trim(), MAX_TEXT) || null;
		// Every node visited counts, so a large subtree without text is
		// bounded too.
		const textOf = (el) => {
			const doc = Object.getOwnPropertyDescriptor(Node.prototype, 'ownerDocument').get.call(el);
			const walk = Document.prototype.createTreeWalker.call(doc, el, NodeFilter.SHOW_ALL);
			let text = '';
			for (let seen = 0; text.length < 4 * MAX_TEXT && seen < 1024 && walk.nextNode(); seen++) {
				const node = walk.currentNode;
				if (node.nodeType === Node.TEXT_NODE) text += head(node.data, 4 * MAX_TEXT);
			}
			// A word can go on in the next node.
			cutOff ||= walk.nextNode() !== null;
			return cut(text);
		};
		const labelledBy = () => {
			const ids = head(attribute(element, 'aria-labelledby') ?? '', 1024)
				.split(/\s+/)
				.filter(Boolean);
			const root = Node.prototype.getRootNode.call(element);
			const parts = [];
			for (const id of ids.slice(0, 8)) {
				const el = root.getElementById
					? (root instanceof Document ? Document : DocumentFragment).prototype.getElementById.call(
							root,
							id
						)
					: null;
				const text = el && textOf(el);
				if (text) parts.push(text);
			}
			return cut(parts.join(' '));
		};
		const labelElement = () => {
			const labels = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(element), 'labels');
			const first = labels?.get?.call(element)?.[0];
			return first ?? Element.prototype.closest.call(element, 'label');
		};
		const label = () => {
			const aria = cut(attribute(element, 'aria-label'));
			if (aria) return aria;
			const named = labelledBy();
			if (named) return named;
			const el = labelElement();
			return el ? textOf(el) : null;
		};
		// Not trimmed: a replay selects by the test id, and a trimmed
		// ` item` would name another element's `item`. Whitespace that stays
		// tells a saved workflow the id may have been rewritten.
		const testId = () => {
			for (const name of ['data-testid', 'data-test', 'data-cy']) {
				const value = head(collapse(attribute(element, name)), MAX_TEXT);
				if (value.trim()) return value;
			}
			return null;
		};
		if (!(element instanceof Element)) return JSON.stringify(none);
		const described = { label: label(), text: textOf(element), test_id: testId() };
		return JSON.stringify({ ...described, cut: cutOff });
	} catch {
		return JSON.stringify(none);
	}
};
