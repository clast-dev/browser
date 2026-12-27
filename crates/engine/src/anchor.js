// The DOM anchor of a picked element (#821, #822), the same on every engine.
//
// A function expression: `(operation, argument) => result`.
// - `describe`, with an element: the anchor JSON string that finds it again
//   in a later document, or null when it is not in the main document's
//   light DOM (a closed shadow root, a detached node) or the page is too big.
// - `find`, with an anchor JSON string: the one element it names in the
//   current document, or null when nothing matches or several elements
//   match and cannot be told apart.
// - `lookup`, with an anchor JSON string: a status, with the element only
//   when it had and still has exactly one match by tag, text, context,
//   identity attributes and scope.
//
// An anchor is the element's tag, a short slice of its text, the nearest
// heading or labelled ancestor (its context, also a label a person can
// read), how many elements had that same tag, text and context (its
// lookalikes), and its path: the nearest ancestor with an id unique in the
// document (or the root element), then one [tag, index among same-tag
// siblings] step per level. The element the path leads to is the one while
// it is a lookalike and their number is unchanged; otherwise the only
// lookalike is. A removed element therefore never hands its note to a
// lookalike that moved into its place.
//
// The role and accessible name, when it has them, are for its label only:
// nothing finds an element by them, and anchors saved without them work.
//
// Page text is untrusted, and page scripts can shadow DOM properties (a
// form control named `id` hides the form's `id`), so every DOM read goes
// through the prototypes' own getters and methods, all work is bounded, and
// a failed read produces no legacy result or an unreadable lookup.
/* eslint-disable-next-line @typescript-eslint/no-unused-expressions -- evaluated by the engine as an expression */
(operation, argument) => {
	const doc = document;
	const getter = (proto, name) => {
		const get = Object.getOwnPropertyDescriptor(proto, name).get;
		return (node) => get.call(node);
	};
	const parentOf = getter(Node.prototype, 'parentElement');
	const tagOf = getter(Element.prototype, 'localName');
	const idOf = getter(Element.prototype, 'id');
	const previousOf = getter(Element.prototype, 'previousElementSibling');
	const childrenOf = getter(Element.prototype, 'children');
	const attribute = (el, name) => Element.prototype.getAttribute.call(el, name);
	const byTag = (name) => Document.prototype.getElementsByTagName.call(doc, name);
	const root = (id) => Document.prototype.getElementById.call(doc, id);
	const top = getter(Document.prototype, 'documentElement')(doc);
	const MAX_DEPTH = 64;
	const MAX_ELEMENTS = 5000;
	const MAX_TEXT = 64;
	const MAX_ANCHOR_BYTES = 4096; // engine::MAX_ANCHOR

	const cut = (value) =>
		(value ?? '')
			.slice(0, 4 * MAX_TEXT)
			.replace(/\s+/g, ' ')
			.trim()
			.slice(0, MAX_TEXT);
	// The element's first text, reading only as much as the slice needs. No one
	// sees the text of a script or a style: `code` adds it, for older anchors.
	const textOf = (el, code = false) => {
		const walk = Document.prototype.createTreeWalker.call(doc, el, NodeFilter.SHOW_TEXT);
		let text = '';
		for (let seen = 0; text.length < 4 * MAX_TEXT && seen < 256 && walk.nextNode(); seen++) {
			const parent = parentOf(walk.currentNode);
			if (!code && parent && /^(script|style|noscript)$/.test(tagOf(parent))) continue;
			text += walk.currentNode.data.slice(0, 4 * MAX_TEXT);
		}
		return cut(text);
	};
	const uniqueId = (el) => {
		const id = idOf(el);
		if (!id) return null;
		const all = Document.prototype.querySelectorAll.call(doc, '#' + CSS.escape(id));
		return all.length === 1 ? id : null;
	};
	const isHeading = (el) => /^h[1-6]$/.test(tagOf(el)) || attribute(el, 'role') === 'heading';

	// The nearest heading before `el` in document order, looking at each
	// ancestor's earlier siblings and their last heading.
	const headingBefore = (el) => {
		let depth = 0;
		for (let node = el; node && depth++ < MAX_DEPTH; node = parentOf(node)) {
			if (node !== el && isHeading(node)) return node;
			let siblings = 0;
			for (let sib = previousOf(node); sib && siblings++ < 64; sib = previousOf(sib)) {
				if (isHeading(sib)) return sib;
				const inner = Element.prototype.querySelectorAll.call(
					sib,
					'h1,h2,h3,h4,h5,h6,[role=heading]'
				);
				if (inner.length) return inner[inner.length - 1];
			}
		}
		return null;
	};

	const contextOf = (el) => {
		let depth = 0;
		for (let node = parentOf(el); node && depth++ < MAX_DEPTH; node = parentOf(node)) {
			const label = cut(attribute(node, 'aria-label'));
			if (label) return { kind: attribute(node, 'role') || tagOf(node), text: label };
		}
		const heading = headingBefore(el);
		const text = heading && textOf(heading);
		return text ? { kind: 'heading', text } : null;
	};

	// Native roles whose name in every engine's snapshot is not the tag's.
	const nativeRoles = {
		aside: 'complementary',
		fieldset: 'group',
		h1: 'heading',
		h2: 'heading',
		h3: 'heading',
		h4: 'heading',
		h5: 'heading',
		h6: 'heading',
		li: 'listitem',
		nav: 'navigation',
		ol: 'list',
		ul: 'list'
	};
	const roleOf = (el, name) => {
		const explicit = cut(attribute(el, 'role')).split(' ', 1)[0];
		if (/^(none|presentation|generic)$/.test(explicit)) return '';
		if (/^[a-z][a-z0-9-]{0,31}$/.test(explicit)) return explicit;
		if (name && tagOf(el) === 'section') return 'region';
		return Object.hasOwn(nativeRoles, tagOf(el)) ? nativeRoles[tagOf(el)] : '';
	};
	// The name its author gave it. What its text names has none here.
	const nameOf = (el) => {
		const referenced = (attribute(el, 'aria-labelledby') ?? '')
			.slice(0, 4 * MAX_TEXT)
			.split(/\s+/, 8)
			.map((id) => {
				const label = id && root(id);
				return label ? textOf(label) : '';
			})
			.join(' ');
		const given = cut(referenced) || cut(attribute(el, 'aria-label'));
		if (given) return given;
		if (tagOf(el) === 'img') return cut(attribute(el, 'alt'));
		if (tagOf(el) !== 'fieldset') return '';
		const legend = [...childrenOf(el)].find((child) => tagOf(child) === 'legend');
		return legend ? textOf(legend) : '';
	};

	const same = (a, b) =>
		(a?.kind ?? null) === (b?.kind ?? null) && (a?.text ?? null) === (b?.text ?? null);
	const isLookalike = (anchor, el, code) =>
		tagOf(el) === anchor.tag &&
		textOf(el, code) === anchor.text &&
		same(contextOf(el), anchor.context);
	// The elements with the anchor's tag, text and context; null when the
	// page has too many of that tag to read.
	const lookalikes = (anchor, code = false) => {
		const all = byTag(anchor.tag);
		if (all.length > MAX_ELEMENTS) return null;
		return [...all].filter((el) => isLookalike(anchor, el, code));
	};
	// Those of a saved anchor, whose text can still hold a script's or style's.
	const savedLookalikes = (anchor) => {
		const alike = lookalikes(anchor);
		return alike?.length === 0 ? lookalikes(anchor, true) : alike;
	};

	const identityAttributes = ['aria-label', 'name', 'type', 'placeholder', 'alt', 'role'];
	const identityOf = (el) => identityAttributes.map((name) => cut(attribute(el, name)));
	const scopeOf = (el) => {
		let landmark = null;
		let depth = 0;
		for (let node = parentOf(el); node; node = parentOf(node)) {
			if (depth++ >= MAX_DEPTH) throw new Error('anchor scope is too deep');
			const id = uniqueId(node);
			if (id !== null) return ['id', id, ''];
			if (landmark) continue;
			const tag = tagOf(node);
			const label = cut(attribute(node, 'aria-label') || attribute(node, 'aria-labelledby'));
			if (
				/^(header|nav|main|aside|footer|form|dialog)$/.test(tag) ||
				(label && /^(section|article)$/.test(tag))
			) {
				landmark = ['landmark', tag, label];
			}
		}
		return landmark ?? ['root', '', ''];
	};
	const sameParts = (a, b) => a.every((value, i) => value === b[i]);
	const strictMatches = (alike, { identity, scope }) =>
		alike.filter((el) => sameParts(identity, identityOf(el)) && sameParts(scope, scopeOf(el)));

	// Index among same-tag siblings.
	const nthOfType = (node) => {
		let nth = 0;
		for (let sib = previousOf(node); sib; sib = previousOf(sib)) {
			if (tagOf(sib) === tagOf(node)) nth++;
		}
		return nth;
	};

	const describe = (el) => {
		if (!(el instanceof Element) || Node.prototype.getRootNode.call(el) !== doc) return null;
		const path = [];
		let node = el;
		let id = null;
		while (node !== top && !(id = uniqueId(node))) {
			if (!parentOf(node) || path.length >= MAX_DEPTH) return null;
			path.unshift([tagOf(node), nthOfType(node)]);
			node = parentOf(node);
		}
		const anchor = { root: id, path, tag: tagOf(el), text: textOf(el), context: contextOf(el) };
		const alike = lookalikes(anchor);
		if (!alike) return null;
		const legacy = { ...anchor, lookalikes: alike.length };
		try {
			const identity = identityOf(el);
			const scope = scopeOf(el);
			const strict = { identity, scope, count: strictMatches(alike, { identity, scope }).length };
			const name = nameOf(el);
			const role = roleOf(el, name);
			const label = { ...(role && { role }), ...(name && { name }) };
			for (const extra of [{ ...label, strict }, { strict }]) {
				const saved = JSON.stringify({ ...legacy, ...extra });
				if (new TextEncoder().encode(saved).length <= MAX_ANCHOR_BYTES) return saved;
			}
		} catch {
			// A failed strict read still leaves a usable legacy note anchor.
		}
		return JSON.stringify(legacy);
	};

	const find = (json) => {
		const anchor = JSON.parse(json);
		const alike = savedLookalikes(anchor);
		if (!alike?.length) return null;
		let node = anchor.root === null ? top : root(anchor.root);
		for (const [tag, nth] of anchor.path.slice(0, MAX_DEPTH)) {
			node = node && [...childrenOf(node)].filter((child) => tagOf(child) === tag)[nth];
		}
		if (node && alike.length === anchor.lookalikes && alike.includes(node)) return node;
		// Off its path, only an element that had no lookalike is itself.
		return anchor.lookalikes === 1 && alike.length === 1 ? alike[0] : null;
	};

	const lookup = (json) => {
		let anchor;
		try {
			anchor = JSON.parse(json);
		} catch {
			return { status: 'invalid' };
		}
		const parts = (values, size) =>
			Array.isArray(values) && values.length === size && values.every((v) => typeof v === 'string');
		if (
			!anchor ||
			typeof anchor.tag !== 'string' ||
			!anchor.tag ||
			anchor.tag === '*' ||
			typeof anchor.text !== 'string' ||
			!Array.isArray(anchor.path) ||
			!Number.isInteger(anchor.lookalikes) ||
			anchor.lookalikes < 1 ||
			(anchor.context !== null &&
				(typeof anchor.context?.kind !== 'string' || typeof anchor.context?.text !== 'string'))
		) {
			return { status: 'invalid' };
		}
		if (anchor.strict === undefined) return { status: 'unreadable' };
		const { identity, scope, count } = anchor.strict ?? {};
		if (
			!parts(identity, identityAttributes.length) ||
			!parts(scope, 3) ||
			!['id', 'landmark', 'root'].includes(scope[0]) ||
			!Number.isInteger(count) ||
			count < 1 ||
			count > MAX_ELEMENTS
		) {
			return { status: 'invalid' };
		}
		const alike = savedLookalikes(anchor);
		if (!alike) return { status: 'unreadable' };
		const matches = strictMatches(alike, { identity, scope });
		if (!matches.length) return { status: 'missing' };
		if (matches.length !== 1 || count !== 1 || (!anchor.text && !identity.some(Boolean))) {
			return { status: 'ambiguous' };
		}
		return { status: 'found', element: matches[0] };
	};

	try {
		if (operation === 'describe') return describe(argument);
		if (operation === 'find') return find(argument);
		if (operation === 'lookup') return lookup(argument);
	} catch {
		// A page that broke a DOM read: no anchor, or nothing found.
	}
	return operation === 'lookup' ? { status: 'unreadable' } : null;
};
