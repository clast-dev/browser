// An element's markup and the selectors that find it, the same on every
// engine.
//
// A function expression: `(element, selector, depth, name) => JSON string`.
// `element` is the element to inspect, or null to inspect the first match of
// the CSS `selector`. `name` is the element's accessible name as a snapshot
// has it, or null: only this script can tell whether it holds what a password
// field does. Answers `{ status: 'invalid' }` for a selector that does
// not parse, `{ status: 'none' }` when nothing matches, and else
// `{ status: 'ok', inspected }`, whose fields are `Inspected` in lib.rs.
//
// It only reads: no attribute, focus or scroll position changes. It runs in an
// isolated world, so page scripts cannot patch what it calls. A form control
// named `id` still hides its form's `id` there, so reads go through the
// prototypes' getters. Another frame's nodes are no `instanceof` this one's
// classes, so types are told by `nodeType` and tag.
/* eslint-disable-next-line @typescript-eslint/no-unused-expressions -- evaluated by the engine as an expression */
(element, selector, depth, name) => {
	const MAX_NODES = 1500;
	// Characters of the element's tree, of each match's outline, and of one
	// string. A host sends the reply as one line of at most 64 MiB, in which
	// a character can take seven bytes.
	const MAX_TREE = 1 << 19;
	const MAX_OUTLINE = 1 << 16;
	const MAX_STRING = 1 << 14;
	const MAX_LEVELS = 64;
	// The reply nests up to four JSON levels per level of the tree, and the
	// service's parser stops at 128.
	const MAX_DEPTH = 24;
	const MAX_SELECTOR = 2000;
	const TEST_IDS = ['data-testid', 'data-test', 'data-cy'];

	const getter = (proto, name) => {
		const get = Object.getOwnPropertyDescriptor(proto, name).get;
		return (node) => get.call(node);
	};
	const parentNodeOf = getter(Node.prototype, 'parentNode');
	const parentOf = getter(Node.prototype, 'parentElement');
	const childNodesOf = getter(Node.prototype, 'childNodes');
	const documentOf = getter(Node.prototype, 'ownerDocument');
	const tagOf = getter(Element.prototype, 'localName');
	const childrenOf = getter(Element.prototype, 'children');
	const attributesOf = getter(Element.prototype, 'attributes');
	const shadowOf = getter(Element.prototype, 'shadowRoot');
	const attribute = (el, name) => Element.prototype.getAttribute.call(el, name);
	const rootOf = (el) => Node.prototype.getRootNode.call(el);
	const typeOf = getter(Node.prototype, 'nodeType');
	const isElement = (node) => typeOf(node) === Node.ELEMENT_NODE;
	const isShadow = (root) => typeOf(root) === Node.DOCUMENT_FRAGMENT_NODE;
	const query = (root, css) => {
		const inDocument = typeOf(root) === Node.DOCUMENT_NODE ? Document : DocumentFragment;
		const proto = isElement(root) ? Element : inDocument;
		return proto.prototype.querySelectorAll.call(root, css);
	};

	// The document, then the roots a selector run on it does not look into:
	// open shadow roots and same-origin frames, and the closed shadow roots
	// around an element given by its ref. Grows while it is walked.
	const roots = new Set([document]);
	for (let up = element && rootOf(element); up && isShadow(up); up = rootOf(up.host)) roots.add(up);
	for (const each of roots) {
		for (const el of query(each, '*')) {
			const shadow = shadowOf(el);
			if (shadow) roots.add(shadow);
			if (tagOf(el) === 'iframe' || tagOf(el) === 'frame') {
				try {
					if (el.contentDocument) roots.add(el.contentDocument);
				} catch {
					// Another origin's frame.
				}
			}
		}
	}

	let matched = null;
	if (!element) {
		for (const each of roots) {
			try {
				matched = query(each, selector);
			} catch {
				return JSON.stringify({ status: 'invalid' });
			}
			if (matched.length) break;
		}
		if (!matched.length) return JSON.stringify({ status: 'none' });
		element = matched[0];
	}
	const root = rootOf(element);
	const place = isShadow(root) ? 'shadow' : root === document ? 'document' : 'frame';

	// What the password fields hold now never leaves the page, wherever it
	// repeats it. The service hides what it knows of earlier values.
	const collapse = (text) => text.replace(/\s+/g, ' ').trim();
	// An `input` inside an `svg` is no field and has no value.
	const held = [...roots]
		.flatMap((each) => [...query(each, 'input[type=password i]')])
		.flatMap((field) => [field.value ?? '', field.defaultValue ?? ''])
		.flatMap((value) => [value, collapse(value)]);
	const passwords = [...new Set(held)].filter(Boolean).sort((a, b) => b.length - a.length);
	// Joined only at the end: a password such as `secr` would match in the
	// marks themselves, and a page with many of them grow the text each time.
	const long = passwords.filter((password) => password.length > 3);
	const character = (code) => (code <= 0x10ffff ? String.fromCodePoint(code) : '');
	const entities = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'" };
	// One encoding undone: of a URL, of a form, of a script's or JSON's
	// string, and of HTML.
	const DECODERS = [
		(text) =>
			text.replace(/(%[0-9a-f]{2})+/gi, (run) => {
				try {
					return decodeURIComponent(run);
				} catch {
					return run;
				}
			}),
		(text) => text.replace(/\+/g, ' '),
		(text) =>
			text.replace(/\\(?:u([0-9a-f]{4})|x([0-9a-f]{2})|([^]))/gi, (_, u, x, plain) =>
				plain ? ({ n: '\n', r: '\r', t: '\t' }[plain] ?? plain) : character(parseInt(u ?? x, 16))
			),
		(text) =>
			text.replace(/&(?:#x([0-9a-f]+)|#(\d+)|(amp|lt|gt|quot|apos));/gi, (_, hex, decimal, name) =>
				name ? entities[name.toLowerCase()] : character(parseInt(hex ?? decimal, hex ? 16 : 10))
			)
	];
	// Whether `text` holds one of `sought` under up to three encodings.
	const isEncoded = (text, sought) => {
		// Longer strings are not shown.
		if (text.length > MAX_STRING || !/[%+\\&]/.test(text)) return false;
		const views = new Set([text]);
		for (let round = 0; round < 3; round++) {
			for (const view of [...views]) for (const decode of DECODERS) views.add(decode(view));
		}
		views.delete(text);
		return [...views].some(
			(view) => passwords.includes(view.trim()) || sought.some((password) => view.includes(password))
		);
	};
	// What is left of `text` around the passwords in it. They are looked for in
	// the whole text: one may begin inside another, or inside itself.
	const around = (text) => {
		const ranges = [];
		for (const password of long) {
			for (let at = text.indexOf(password); at >= 0; ) {
				const end = at + password.length;
				ranges.push([at, end]);
				const inside = text.lastIndexOf(password, end - 1);
				at = inside > at ? inside : text.indexOf(password, end);
			}
		}
		ranges.sort((a, b) => a[0] - b[0]);
		const parts = [];
		let hidden = 0;
		for (const [start, end] of ranges) {
			if (start >= hidden) parts.push(text.slice(hidden, start));
			hidden = Math.max(hidden, end);
		}
		return [...parts, text.slice(hidden)];
	};
	const hide = (text) => {
		if (!passwords.length) return text;
		if (passwords.includes(text.trim())) return '[secret]';
		const parts = around(text);
		// Where an encoded password is in it is not worked out. It may begin
		// inside one that is not encoded.
		const absent = long.filter((password) => !text.includes(password));
		if (isEncoded(text, absent) || isEncoded(parts.join(' '), long)) return '[secret]';
		return parts.join('[secret]');
	};

	// The value of a field people fill in, and of a hidden one, is data or a
	// token, not structure. A control's own value (a radio's) is structure.
	const OWN_VALUES = ['button', 'checkbox', 'image', 'radio', 'reset', 'submit'];
	const hidesValue = (el) =>
		tagOf(el) === 'input' && !OWN_VALUES.includes((attribute(el, 'type') ?? '').toLowerCase());

	let room = MAX_TREE;
	let nodes = 0;
	const fits = () => nodes < MAX_NODES && room > MAX_STRING;
	// Strings are left whole, so that none ends in half a credential. One too
	// long to show costs the rest of the tree nothing.
	const whole = (text) => {
		if (text.length > Math.min(MAX_STRING, room)) return `[${text.length} characters]`;
		room -= text.length;
		return hide(text);
	};
	const attributesIn = (el) =>
		[...attributesOf(el)].slice(0, 64).map(({ name, value }) => {
			if (value && name === 'value' && hidesValue(el)) return [name, '[redacted]'];
			if (value && name === 'srcdoc') return [name, `[${value.length} characters]`];
			return [whole(name), whole(value)];
		});
	const SILENT = ['script', 'style', 'noscript', 'iframe', 'frame', 'object', 'template'];
	const treeOf = (el, left) => {
		nodes++;
		const tag = tagOf(el);
		const node = { tag: whole(tag), attributes: attributesIn(el), children: [], omitted: 0 };
		if (SILENT.includes(tag)) return node;
		if (tag === 'textarea') {
			if (childNodesOf(el).length) node.children.push('[redacted]');
			return node;
		}
		const add = (parent, into) => {
			for (const child of childNodesOf(parent)) {
				if (typeOf(child) === Node.TEXT_NODE) {
					const text = collapse(child.data);
					if (!text) continue;
					if (fits()) {
						nodes++;
						into.children.push(whole(text));
					} else into.omitted++;
				} else if (isElement(child)) {
					if (left > 0 && fits()) into.children.push(treeOf(child, left - 1));
					else into.omitted++;
				}
			}
		};
		const shadow = shadowOf(el);
		if (shadow) {
			const inner = {
				tag: 'template',
				attributes: [['shadowrootmode', 'open']],
				children: [],
				omitted: 0
			};
			add(shadow, inner);
			node.children.push(inner);
		}
		add(el, node);
		return node;
	};
	const outline = (el) => {
		room = MAX_OUTLINE;
		nodes = 0;
		return treeOf(el, 0);
	};

	// Whether a build tool or a framework made this name up, so that the next
	// release or the next render has another.
	const generated = (name) => {
		if (/^(css|sc|jsx|jss|svelte|emotion|ember|radix|headlessui|mui|react-aria)-?[\w:]*\d/i.test(name))
			return true;
		if (/^(css|sc|jsx|svelte|emotion)-/i.test(name) || /^:?[rR][\w]*:$|[«»]/.test(name)) return true;
		// The hash CSS modules add, `Link___MAuNs`, but not BEM's `card__title`.
		const hash = /__([\w-]{5,8})$/.exec(name)?.[1].replace(/^_/, '') ?? '';
		if (/\d|[A-Z].*[A-Z]/.test(hash.slice(1))) return true;
		return name.split(/[-_:.]+/).some((part) => {
			if (/^\d{4,}$/.test(part) || /^[a-z]+\d{4,}$/i.test(part)) return true;
			if (/^[0-9a-f]{6,}$/i.test(part) && /\d/.test(part)) return true;
			if (part.length < 5) return false;
			// Digits inside, not only at the end as in `step2`.
			if (/\d[a-z]/i.test(part) && /[a-z]/i.test(part)) return true;
			if (/^[^aeiouy\d]{6,}$/i.test(part)) return true;
			const humps = part.match(/[A-Z]+[a-z]*|[a-z]+/g) ?? [];
			return humps.length > 2 && part.length / humps.length <= 2;
		});
	};

	const quote = (value) =>
		`"${value.replace(/["\\]/g, '\\$&').replace(/[\0-\x1f\x7f]/g, (c) => `\\${c.charCodeAt(0).toString(16)} `)}"`;
	const isUsable = (value) => value && value.length <= 100 && hide(value) === value;
	const typeSelector = (el) => (hide(tagOf(el)) === tagOf(el) ? CSS.escape(tagOf(el)) : '*');
	// The service drops a selector with a name it hides the value of. Not
	// using these leaves another in its place.
	const isSecretName = (name) =>
		/token|csrf|xsrf|secret|pass|auth|sess|nonce|key|sig|cookie|cred|bearer|hmac|jwt|otp|pwd|saml|assertion|verifi|-code/i.test(name) ||
		/(^|-)(pin|sid|cvv|cvc)(-|$)/i.test(name);
	const isState =
		/^data-(v-|react|radix|headlessui|state|active|selected|open|focus|hover|index|highlighted|disabled|loading)/;
	const NAMED = ['name', 'aria-label', 'placeholder', 'alt', 'title', 'for', 'href', 'type', 'role'];

	// The ways to name `el` by itself, most stable first, without checking
	// what else they match: [kind, css, generated].
	const simple = (el) => {
		const tag = typeSelector(el);
		const found = [];
		for (const name of TEST_IDS) {
			const value = attribute(el, name);
			if (isUsable(value)) found.push(['test_id', `[${name}=${quote(value)}]`, false]);
		}
		const id = attribute(el, 'id');
		if (isUsable(id)) found.push(['id', `#${CSS.escape(id)}`, generated(id)]);
		const data = [...attributesOf(el)]
			.map((a) => a.name)
			.filter((name) => /^data-[a-z-]+$/.test(name) && !TEST_IDS.includes(name) && !isState.test(name));
		for (const name of [...NAMED.slice(0, 2), ...data.slice(0, 4), ...NAMED.slice(2)]) {
			const value = attribute(el, name);
			if (!isUsable(value) || !isUsable(name) || isSecretName(name)) continue;
			// A query string can carry anything, a token included.
			if (name === 'href' && /[?#]|^javascript:/i.test(value)) continue;
			const volatile = (name === 'for' || name.startsWith('data-')) && generated(value);
			found.push(['attribute', `${tag}[${name}=${quote(value)}]`, volatile]);
		}
		const classes = (attribute(el, 'class') ?? '').split(/\s+/).filter(isUsable).slice(0, 16);
		const own = classes.filter((name) => !generated(name));
		const css = (names) => tag + names.map((name) => `.${CSS.escape(name)}`).join('');
		for (const name of own.slice(0, 4)) found.push(['class', css([name]), false]);
		if (own.length > 1) found.push(['class', css(own.slice(0, 4)), false]);
		const made = classes.filter(generated);
		if (made.length) found.push(['class', css(made.slice(0, 4)), true]);
		return found;
	};
	const matches = (css) => query(root, css);
	const isOnly = (css, el) => {
		const all = matches(css);
		return all.length === 1 && all[0] === el;
	};

	const ancestors = [];
	for (let up = parentOf(element); up && ancestors.length < MAX_LEVELS; up = parentOf(up)) {
		ancestors.push(up);
	}
	const anchorOf = (el) =>
		simple(el).find(([kind, css, made]) => !made && kind !== 'class' && isOnly(css, el))?.[1] ?? null;
	const step = (el) => {
		const name = typeSelector(el);
		const parent = parentNodeOf(el);
		const siblings = parent ? [...childNodesOf(parent)].filter(isElement) : [el];
		if (name === '*') return `*:nth-child(${siblings.indexOf(el) + 1})`;
		const same = siblings.filter((n) => tagOf(n) === tagOf(el));
		return same.length > 1 ? `${name}:nth-of-type(${same.indexOf(el) + 1})` : name;
	};
	// Child steps from the nearest ancestor with a name of its own, or from
	// the top of the tree.
	const pathTo = (el) => {
		const steps = [];
		for (let up = el; up; up = parentOf(up)) {
			const anchor = up !== el && anchorOf(up);
			if (anchor) return [anchor, ...steps].join(' > ');
			if (steps.length >= MAX_LEVELS) return null;
			steps.unshift(step(up));
		}
		return steps.join(' > ');
	};

	// Also when only the parts together make up a password.
	const isShowable = (css) => css.length <= MAX_SELECTOR && hide(css) === css;
	const candidates = [];
	const offer = (kind, css, made) => {
		if (!isShowable(css)) return;
		const all = matches(css);
		if (![...all].includes(element) || candidates.some((c) => c.selector === css)) return;
		const unique = all.length === 1 && place === 'document';
		candidates.push({ kind, selector: css, matches: all.length, unique, generated: made });
	};
	const own = simple(element);
	for (const [kind, css, made] of own) offer(kind, css, made);
	const above = ancestors.find(anchorOf);
	if (above && !candidates.some((c) => c.matches === 1 && !c.generated)) {
		const anchor = anchorOf(above);
		const tag = typeSelector(element);
		const inside = [...own.filter(([, , made]) => !made).map(([, css]) => css), tag];
		const only = inside.map((css) => `${anchor} ${css}`).find((css) => isOnly(css, element));
		if (only) offer('structure', only, false);
	}
	const path = pathTo(element);
	if (path) offer('structure', path, false);

	// The selector of every element like this one: the items of the list it
	// is in, or the same part of each item.
	const ITEMS = ['li', 'tr', 'option', 'dt', 'dd'];
	const shape = (el) => {
		if (ITEMS.includes(tagOf(el))) return tagOf(el);
		const names = [...attributesOf(el)]
			.map((a) => a.name)
			.filter((name) => !/^(id|class|style|aria-|tabindex)/.test(name) && !isState.test(name));
		const first = childrenOf(el)[0];
		return [tagOf(el), ...names.sort(), first ? tagOf(first) : ''].join(' ');
	};
	const similar = () => {
		let inner = [];
		for (const item of [element, ...ancestors.slice(0, 4)]) {
			const parent = parentOf(item);
			if (!parent || tagOf(item) === 'body') return null;
			const own = shape(item);
			const alike = [...childrenOf(parent)].filter((el) => shape(el) === own);
			if (alike.length > 1) {
				const holder = anchorOf(parent) ?? pathTo(parent);
				const tag = typeSelector(item);
				const names = simple(item).filter(([, , made]) => !made);
				const shared = names.filter(([, css]) =>
					alike.every((el) => Element.prototype.matches.call(el, css))
				);
				const options = [
					...shared.filter(([kind]) => kind === 'test_id').map(([, css]) => css),
					...(holder ? [`${holder} > ${tag}`] : []),
					...(holder ? shared.map(([, css]) => `${holder} > ${css}`) : [])
				];
				const exact = options.find((css) => matches(css).length === alike.length);
				const items = exact ?? options[0];
				if (!items) return null;
				const css = [items, ...inner].join(' > ');
				if (!isShowable(css)) return null;
				const all = matches(css);
				return all.length > 1 && [...all].includes(element)
					? { selector: css, matches: all.length }
					: null;
			}
			inner = [step(item), ...inner];
		}
		return null;
	};

	// Outermost first, through shadow hosts and frames.
	const names = [];
	for (let up = element; up && names.length < 12; ) {
		const [kind, css] = simple(up).find(([kind, , made]) => !made && kind !== 'attribute') ?? [];
		const tag = hide(tagOf(up)).slice(0, 100);
		// A class comes with its tag.
		names.unshift(hide(kind === 'class' ? css : tag + (css ?? '')));
		const parent = parentNodeOf(up);
		if (!parent) break;
		if (isElement(parent)) up = parent;
		else if (isShadow(parent)) {
			names.unshift('(shadow root)');
			up = parent.host;
		} else {
			const frame = parent === document ? null : (documentOf(up).defaultView?.frameElement ?? null);
			if (frame) names.unshift('(frame)');
			up = frame;
		}
	}

	return JSON.stringify({
		status: 'ok',
		inspected: {
			url: location.href,
			place,
			path: names,
			tree: treeOf(element, Math.min(depth, MAX_DEPTH)),
			candidates,
			// WebKit's snapshots cut a name at 256 characters, perhaps in the
			// middle of a password.
			hides_name: name !== null && (name.length > 200 || hide(collapse(name)) !== collapse(name)),
			similar: similar(),
			matched: matched && {
				count: matched.length,
				first: matched.length > 1 ? [...matched].slice(0, 5).map(outline) : []
			}
		}
	});
};
