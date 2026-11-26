// Main-frame light DOM projection, not WebKit's platform accessibility tree.
// All state lives in the isolated content world and never appears in the DOM.
// page.rs evaluates this file as a function expression and calls it.
// eslint-disable-next-line @typescript-eslint/no-unused-expressions
(function (operation, argument) {
	const maxNewRefs = 512;
	const maxRefs = 2048;
	const normalize = (value) => (value ?? '').slice(0, 256).replace(/\s+/g, ' ').trim();
	const state = (globalThis.__clastPage ??= {
		ids: new WeakMap(),
		nodes: new Map()
	});
	if (!state.listening) {
		state.listening = true;
		// A back/forward-cache restore can revive both this global and its nodes.
		const clear = () => {
			state.ids = new WeakMap();
			state.nodes.clear();
			state.stopMarkers?.();
		};
		addEventListener(
			'pagehide',
			(event) => {
				if (event.isTrusted) clear();
			},
			true
		);
		addEventListener(
			'pageshow',
			(event) => {
				if (event.isTrusted && event.persisted) clear();
			},
			true
		);
	}

	// 'instant' overrides CSS scroll-behavior: smooth, so the box read next
	// is where the element ends up, not a frame of the animation.
	const instantScroll = { block: 'nearest', inline: 'nearest', behavior: 'instant' };

	function pruneRefs() {
		for (const [ref, node] of state.nodes) {
			if (!node.isConnected) {
				state.nodes.delete(ref);
				state.ids.delete(node);
			}
		}
	}

	// The flat-tree parent: a slotted node's slot, a shadow root's host.
	function parentOf(node) {
		if (node.assignedSlot) return node.assignedSlot;
		const parent = node.parentNode;
		return parent instanceof ShadowRoot ? parent.host : node.parentElement;
	}

	// An ancestor's overflow clips a node only when that ancestor lies on the
	// node's containing-block chain: static ancestors do not clip an
	// absolutely positioned node, and no ancestor clips a fixed one unless it
	// creates a containing block for it.
	function containsFixed(style) {
		return (
			style.transform !== 'none' ||
			style.perspective !== 'none' ||
			style.filter !== 'none' ||
			/paint|layout|strict|content/.test(style.contain)
		);
	}

	// Top-layer elements render outside every ancestor's overflow.
	const topLayer = [':modal', ':popover-open', ':fullscreen'].filter((selector) => {
		try {
			document.documentElement.matches(selector);
			return true;
		} catch {
			return false;
		}
	});
	const inTopLayer = (element) => topLayer.some((selector) => element.matches(selector));

	// Overflow does not apply to ordinary inline boxes, whose client size is 0.
	function clipsOverflow(element, style) {
		if (style.display === 'inline') return null;
		if (style.overflowX === 'visible' && style.overflowY === 'visible') return null;
		// client* are untransformed CSS pixels; a scaled clipper's box is not.
		// A rotated one is approximated by its bounding box.
		const box = element.getBoundingClientRect();
		const scaleX = element.offsetWidth ? box.width / element.offsetWidth : 1;
		const scaleY = element.offsetHeight ? box.height / element.offsetHeight : 1;
		const left = box.left + element.clientLeft * scaleX;
		const top = box.top + element.clientTop * scaleY;
		return [
			style.overflowX === 'visible' ? -Infinity : left,
			style.overflowY === 'visible' ? -Infinity : top,
			style.overflowX === 'visible' ? Infinity : left + element.clientWidth * scaleX,
			style.overflowY === 'visible' ? Infinity : top + element.clientHeight * scaleY
		];
	}

	// The part of `node`'s border box inside `area` and every clipping
	// ancestor, as [left, top, right, bottom] in client coordinates, or null
	// when nothing of it shows. The root and body overflow apply to the
	// viewport, which `area` already is.
	function visibleArea(node, area) {
		const box = node.getBoundingClientRect();
		let [left, top, right, bottom] = [
			Math.max(area[0], box.left),
			Math.max(area[1], box.top),
			Math.min(area[2], box.right),
			Math.min(area[3], box.bottom)
		];
		let position = getComputedStyle(node).position;
		for (
			let element = inTopLayer(node) ? null : parentOf(node);
			element && element !== document.body && element !== document.documentElement;
			element = inTopLayer(element) ? null : parentOf(element)
		) {
			if (left >= right || top >= bottom) return null;
			const style = getComputedStyle(element);
			if (style.display === 'contents') continue;
			const contains =
				containsFixed(style) ||
				(position !== 'fixed' && (position !== 'absolute' || style.position !== 'static'));
			if (!contains) continue;
			const clip = clipsOverflow(element, style);
			if (clip) {
				left = Math.max(left, clip[0]);
				top = Math.max(top, clip[1]);
				right = Math.min(right, clip[2]);
				bottom = Math.min(bottom, clip[3]);
			}
			position = style.position;
		}
		return left < right && top < bottom ? [left, top, right, bottom] : null;
	}

	function register(node, candidate) {
		const existing = state.ids.get(node);
		if (existing) return existing;
		if (!candidate || state.nodes.size >= maxRefs) return null;
		state.ids.set(node, candidate);
		state.nodes.set(candidate, node);
		return candidate;
	}

	if (operation === 'pick') {
		const [candidate, node] = argument;
		pruneRefs();
		return node?.isConnected ? register(node, candidate) : null;
	}

	if (operation === 'locate') {
		const [candidate, selector] = argument;
		let matches;
		try {
			matches = document.querySelectorAll(selector);
		} catch {
			return JSON.stringify({ status: 'invalid' });
		}
		const node = matches[0];
		if (!node) return JSON.stringify({ status: 'ok', ref: null });
		pruneRefs();
		const ref = register(node, candidate);
		const more = matches.length > 1;
		return JSON.stringify(ref ? { status: 'ok', ref, more } : { status: 'full' });
	}

	// Covered or scrolled out of view still counts as visible, as on Chromium.
	// macOS 13 WebKit before Safari 17.4 lacks checkVisibility; there a box
	// of no size already covers display: none, and only the element's own
	// opacity is read.
	if (operation === 'visible') {
		const node = state.nodes.get(argument);
		if (!node) return JSON.stringify({ status: 'stale' });
		const box = node.getBoundingClientRect();
		const shown = () => {
			if (node.checkVisibility) {
				return node.checkVisibility({ opacityProperty: true, visibilityProperty: true });
			}
			const style = getComputedStyle(node);
			return style.visibility === 'visible' && style.opacity !== '0';
		};
		const visible = node.isConnected && box.width >= 1 && box.height >= 1 && shown();
		return JSON.stringify({ status: 'ok', visible });
	}

	if (operation === 'markers') {
		state.stopMarkers?.();
		const [generation, targets] = argument;
		const anchors = new Map();
		// The one target drawn with a box; an empty note has no badge.
		let outlined;
		for (const [note, ref, outline, reveal] of targets) {
			const node = state.nodes.get(ref);
			if (!node?.isConnected) continue;
			anchors.set(note, node);
			if (outline) outlined = note;
			// Instant, like instantScroll, so measure() below sees the new position.
			if (reveal) node.scrollIntoView({ ...instantScroll, block: 'center' });
		}
		const measure = () => {
			const hidden = [];
			const badges = [];
			let outline = null;
			const viewport = visualViewport;
			const width = viewport?.width ?? innerWidth;
			const height = viewport?.height ?? innerHeight;
			const offsetX = viewport?.offsetLeft ?? 0;
			const offsetY = viewport?.offsetTop ?? 0;
			const scale = viewport?.scale ?? 1;
			for (const [note, node] of anchors) {
				if (!node.isConnected) {
					anchors.delete(note);
					sizes.unobserve(node);
					continue;
				}
				const area = visibleArea(node, [offsetX, offsetY, offsetX + width, offsetY + height]);
				const shown = area && getComputedStyle(node).visibility === 'visible';
				if (shown && note === outlined) {
					outline = [
						(area[0] - offsetX) * scale,
						(area[1] - offsetY) * scale,
						(area[2] - area[0]) * scale,
						(area[3] - area[1]) * scale
					];
				}
				if (note === '') continue;
				if (!shown) {
					hidden.push(note);
				} else {
					badges.push([note, (area[0] - offsetX) * scale, (area[1] - offsetY) * scale]);
				}
			}
			return JSON.stringify({ generation, hidden, badges, outline });
		};
		if (!anchors.size) return measure();

		let frame;
		let quiet = 0;
		const sizes = new ResizeObserver(schedule);
		const mutations = new MutationObserver(schedule);
		const controller = new AbortController();
		state.stopMarkers = () => {
			controller.abort();
			cancelAnimationFrame(frame);
			sizes.disconnect();
			mutations.disconnect();
			delete state.stopMarkers;
		};
		let previous = measure();
		function follow() {
			frame = undefined;
			const report = measure();
			if (report !== previous) {
				previous = report;
				quiet = 0;
				window.webkit.messageHandlers.clastMarkers.postMessage(report);
			} else {
				quiet++;
			}
			if (!anchors.size) state.stopMarkers();
			// An anchor can move offscreen with an unchanged report, so keep
			// following while a transition or animation moves one.
			else if (quiet < 2 || anchorMoving()) schedule();
			else quiet = 0;
		}
		// Asks the document rather than counting start and end events, so a
		// transition already running when this set replaced the last one, or
		// still in its delay, still counts.
		function anchorMoving() {
			return document.getAnimations().some((animation) => {
				const target = animation.effect?.target;
				return (
					animation.playState === 'running' &&
					target instanceof Node &&
					[...anchors.values()].some((node) => target.contains(node))
				);
			});
		}
		function schedule() {
			if (frame === undefined && !controller.signal.aborted) frame = requestAnimationFrame(follow);
		}

		const events = { capture: true, passive: true, signal: controller.signal };
		addEventListener('scroll', schedule, events);
		addEventListener('resize', schedule, events);
		addEventListener('load', schedule, events);
		// Transitions, animations and font swaps move anchors without a
		// resize or mutation; these restart following once it has stopped.
		for (const type of [
			'transitionrun',
			'transitionstart',
			'transitionend',
			'transitioncancel',
			'animationstart',
			'animationend',
			'animationcancel'
		]) {
			addEventListener(type, schedule, events);
		}
		document.fonts?.addEventListener('loadingdone', schedule, { signal: controller.signal });
		visualViewport?.addEventListener('scroll', schedule, events);
		visualViewport?.addEventListener('resize', schedule, events);
		for (const node of anchors.values()) sizes.observe(node, { box: 'border-box' });
		mutations.observe(document, {
			subtree: true,
			attributes: true,
			childList: true,
			characterData: true
		});
		return previous;
	}

	if (operation === 'value') {
		// An emptied editable element keeps one placeholder <br>, which is no
		// text; a newline held as text, or several line breaks, are.
		const node = state.nodes.get(argument);
		if (!node?.isConnected) return JSON.stringify({ status: 'stale' });
		if (!node.isContentEditable) return JSON.stringify({ status: 'ok', value: String(node.value) });
		const placeholder = node.textContent === '' && node.querySelectorAll('br').length <= 1;
		const text = placeholder ? '' : node.innerText;
		return JSON.stringify({ status: 'ok', value: text });
	}
	if (operation === 'paste') {
		// As the Chromium engine's PASTE_EVENT: a cancelable `paste` event
		// carrying the text, sent to the focused element, inside open shadow
		// roots too. page.rs inserts the text natively unless it is cancelled.
		let target = document.activeElement ?? document.body ?? document.documentElement;
		while (target.shadowRoot?.activeElement) target = target.shadowRoot.activeElement;
		const clipboardData = new DataTransfer();
		clipboardData.setData('text/plain', argument);
		const event = new ClipboardEvent('paste', {
			clipboardData,
			bubbles: true,
			cancelable: true,
			composed: true
		});
		return JSON.stringify({ insert: target.dispatchEvent(event) });
	}
	if (operation === 'select_option') {
		// The same checks and events as the Chromium engine's SELECT_OPTION:
		// a value matches first, then a label.
		const [ref, wanted] = argument;
		const node = state.nodes.get(ref);
		if (!node?.isConnected) return JSON.stringify({ status: 'stale' });
		// Focus first, as Chromium does: a focus handler may replace the select
		// or repopulate its options, so everything below sees the result.
		node.focus({ preventScroll: true });
		if (!node.isConnected) return JSON.stringify({ status: 'stale' });
		const fail = (reason) => JSON.stringify({ status: 'rejected', reason });
		if (!(node instanceof HTMLSelectElement)) return fail('not a select');
		// Also disabled by an enclosing disabled fieldset.
		if (node.matches(':disabled')) return fail('the select is disabled');
		if (node.multiple) return fail('a multiple select takes no single option');
		// A hidden select takes no focus; Chromium's DOM.focus refuses it too.
		if (document.activeElement !== node) return fail('the select cannot take focus');
		const options = Array.from(node.options);
		const option =
			options.find((o) => o.value === wanted) ?? options.find((o) => o.label === wanted);
		if (!option) return fail('no option has that value or label');
		const group = option.parentElement;
		if (option.disabled || (group instanceof HTMLOptGroupElement && group.disabled)) {
			return fail('the option is disabled');
		}
		if (node.selectedIndex !== option.index) {
			node.selectedIndex = option.index;
			node.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
			node.dispatchEvent(new Event('change', { bubbles: true }));
		}
		const shown = node.selectedOptions[0];
		return JSON.stringify({
			status: 'ok',
			value: shown ? shown.value : '',
			label: shown ? shown.label : ''
		});
	}
	if (
		operation === 'click' ||
		operation === 'type' ||
		operation === 'focus' ||
		operation === 'fill'
	) {
		// Synthetic DOM events from the isolated world: page listeners run,
		// but `event.isTrusted` is false. `focus` and `fill` only prepare
		// the element for the native key and text input page.rs sends next.
		const [ref, text] = argument;
		const node = state.nodes.get(ref);
		if (!node?.isConnected) return JSON.stringify({ status: 'stale' });
		node.scrollIntoView?.(instantScroll);
		const box = node.getBoundingClientRect();
		if (!box.width || !box.height || getComputedStyle(node).visibility !== 'visible') {
			return JSON.stringify({ status: 'hidden' });
		}
		if (node.matches(':disabled') || node.getAttribute('aria-disabled') === 'true') {
			return JSON.stringify({ status: 'rejected', reason: 'element is disabled' });
		}
		// Like a pointer press: the element itself must be what the centre of
		// its visible part hits. An oversized element's own centre can lie
		// outside the viewport, where elementFromPoint finds nothing.
		const left = Math.max(box.left, 0);
		const top = Math.max(box.top, 0);
		const right = Math.min(box.right, innerWidth);
		const bottom = Math.min(box.bottom, innerHeight);
		if (right <= left || bottom <= top) return JSON.stringify({ status: 'hidden' });
		const root = node.getRootNode();
		const hit = (root.elementFromPoint ? root : document).elementFromPoint(
			(left + right) / 2,
			(top + bottom) / 2
		);
		if (!hit || (hit !== node && !node.contains(hit))) {
			return JSON.stringify({
				status: 'rejected',
				reason: 'element is covered by another element'
			});
		}
		node.focus?.({ preventScroll: true });
		if (operation === 'click') {
			// SVG and MathML elements have no click().
			if (node.click) node.click();
			else node.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
			return JSON.stringify({ status: 'ok' });
		}
		if (document.activeElement !== node) {
			return JSON.stringify({ status: 'rejected', reason: 'element cannot take focus' });
		}
		if (operation === 'focus') return JSON.stringify({ status: 'ok' });
		if (operation === 'fill') {
			const textual = ['text', 'search', 'url', 'tel', 'email', 'password', 'number'];
			if (
				node instanceof HTMLTextAreaElement ||
				(node instanceof HTMLInputElement && textual.includes(node.type))
			) {
				if (node.readOnly)
					return JSON.stringify({ status: 'rejected', reason: 'element is read-only' });
				node.select();
				return JSON.stringify({ status: 'ok' });
			}
			if (!node.isContentEditable)
				return JSON.stringify({ status: 'rejected', reason: 'not a text field' });
			getSelection().selectAllChildren(node);
			return JSON.stringify({ status: 'ok' });
		}
		// insertText edits at the selection and fires the page's input events.
		if (node.readOnly)
			return JSON.stringify({ status: 'rejected', reason: 'element is read-only' });
		if (document.execCommand('insertText', false, text)) return JSON.stringify({ status: 'ok' });
		return JSON.stringify({ status: 'rejected', reason: 'element does not accept text' });
	}
	if (operation === 'full') {
		const root = document.scrollingElement;
		const fits =
			root &&
			root.scrollWidth <= innerWidth &&
			root.scrollHeight <= innerHeight &&
			scrollX === 0 &&
			scrollY === 0 &&
			visualViewport?.scale === 1;
		return fits
			? JSON.stringify([performance.timeOrigin, location.href, innerWidth, innerHeight])
			: 'overflow';
	}

	const interactive = new Set([
		'button',
		'link',
		'textbox',
		'searchbox',
		'checkbox',
		'radio',
		'combobox',
		'listbox',
		'option',
		'menuitem',
		'menuitemcheckbox',
		'menuitemradio',
		'tab',
		'switch',
		'slider',
		'spinbutton',
		'treeitem',
		// Drawn on with pointer input at points inside it (#817).
		'canvas'
	]);
	const tags = new Map(
		Object.entries({
			article: 'article',
			aside: 'complementary',
			blockquote: 'blockquote',
			canvas: 'canvas',
			button: 'button',
			dialog: 'dialog',
			dl: 'list',
			dt: 'term',
			dd: 'definition',
			fieldset: 'group',
			h1: 'heading',
			h2: 'heading',
			h3: 'heading',
			h4: 'heading',
			h5: 'heading',
			h6: 'heading',
			img: 'img',
			li: 'listitem',
			main: 'main',
			nav: 'navigation',
			ol: 'list',
			ul: 'list',
			optgroup: 'group',
			option: 'option',
			p: 'paragraph',
			progress: 'progressbar',
			summary: 'button',
			table: 'table',
			td: 'cell',
			textarea: 'textbox',
			th: 'columnheader',
			tr: 'row'
		})
	);
	const inputRoles = new Map(
		Object.entries({
			button: 'button',
			checkbox: 'checkbox',
			file: 'button',
			image: 'button',
			number: 'spinbutton',
			radio: 'radio',
			range: 'slider',
			reset: 'button',
			search: 'searchbox',
			submit: 'button'
		})
	);
	const nameFromContents = new Set([
		'button',
		'link',
		'heading',
		'option',
		'menuitem',
		'menuitemcheckbox',
		'menuitemradio',
		'tab',
		'treeitem',
		'columnheader',
		'rowheader'
	]);
	const skipTags = new Set([
		'script',
		'style',
		'noscript',
		'template',
		'iframe',
		'object',
		'embed'
	]);

	function roleOf(node) {
		const explicit = (node.getAttribute('role') ?? '').slice(0, 64).trim().split(/\s+/, 1)[0];
		if (explicit === 'none' || explicit === 'presentation') return '';
		if (interactive.has(explicit) || /^[a-z][a-z0-9-]{0,31}$/.test(explicit)) return explicit;
		if (
			node instanceof HTMLElement &&
			node.isContentEditable &&
			!node.parentElement?.isContentEditable
		) {
			return 'textbox';
		}
		switch (node.localName) {
			case 'a':
				return node.hasAttribute('href') ? 'link' : '';
			case 'input':
				return inputRoles.get(node.type) ?? 'textbox';
			case 'select':
				return node.multiple || node.size > 1 ? 'listbox' : 'combobox';
			default:
				return tags.get(node.localName) ?? '';
		}
	}

	function textOf(root) {
		// Walk all node types so scanning for text has a bound even in an empty
		// subtree. Skip the subtrees the snapshot walk skips, so a name never
		// carries script, style or hidden text.
		const walk = document.createTreeWalker(root, NodeFilter.SHOW_ALL, (child) => {
			if (child.nodeType !== Node.ELEMENT_NODE) return NodeFilter.FILTER_ACCEPT;
			if (
				skipTags.has(child.localName) ||
				child.getAttribute('aria-hidden') === 'true' ||
				child.hasAttribute('inert')
			) {
				return NodeFilter.FILTER_REJECT;
			}
			const style = getComputedStyle(child);
			return style.display === 'none' || style.visibility !== 'visible'
				? NodeFilter.FILTER_REJECT
				: NodeFilter.FILTER_ACCEPT;
		});
		let value = '';
		for (let i = 0; i < 64 && value.length < 256; i++) {
			const child = walk.nextNode();
			if (!child) break;
			if (child.nodeType === Node.TEXT_NODE) value += child.substringData(0, 256 - value.length);
		}
		return normalize(value);
	}

	function nameOf(node, role) {
		const labelledBy = (node.getAttribute('aria-labelledby') ?? '').slice(0, 256).trim();
		const referenced = labelledBy
			.split(/\s+/, 8)
			.map((id) => {
				const label = id && document.getElementById(id);
				return label ? textOf(label) : '';
			})
			.join(' ');
		const direct = normalize(referenced) || normalize(node.getAttribute('aria-label'));
		if (direct) return direct;
		const label = ['input', 'select', 'textarea', 'button'].includes(node.localName)
			? node.labels?.item(0)
			: null;
		if (label) return textOf(label);
		if (role === 'img' || (node.localName === 'input' && node.type === 'image')) {
			return normalize(node.getAttribute('alt'));
		}
		if (node.localName === 'input' && role === 'button') {
			return (
				normalize(node.getAttribute('value')) ||
				{ submit: 'Submit', reset: 'Reset', file: 'Choose File' }[node.type] ||
				''
			);
		}
		return (
			(nameFromContents.has(role) && textOf(node)) ||
			normalize(node.getAttribute('title')) ||
			normalize(node.getAttribute('placeholder'))
		);
	}

	// The first new ref number, or [that, root ref] for one element's subtree.
	const [firstRef, rootRef] = Array.isArray(argument) ? argument : [argument, null];
	let issued = 0;
	let visited = 0;
	let truncated = false;
	let remaining = 64 * 1024;
	const lines = [];
	// The live form value, which the DOM's attributes do not reflect.
	function valueOf(node) {
		if (node instanceof HTMLSelectElement) {
			return normalize([...node.selectedOptions].map((option) => option.label).join(', '));
		}
		if (node instanceof HTMLTextAreaElement) return node.value.slice(0, 256);
		if (
			node instanceof HTMLInputElement &&
			!/^(button|checkbox|file|hidden|image|password|radio|reset|submit)$/.test(node.type)
		) {
			return node.value.slice(0, 256);
		}
		return '';
	}

	function line(depth, role, name, suffix = '') {
		const value = `${'  '.repeat(depth)}- ${role}${name ? ` ${JSON.stringify(name)}` : ''}${suffix}\n`;
		remaining -= value.length;
		if (remaining >= 0) lines.push(value);
		else truncated = true;
	}

	function walk(node, depth, parentName, nesting, visible) {
		if (++visited > 4096 || nesting > 64) {
			truncated = true;
			return;
		}
		if (node.nodeType === Node.TEXT_NODE) {
			const name = normalize(node.substringData(0, 256));
			if (visible && name && name !== parentName) line(depth, 'text', name);
			return;
		}
		if (
			node.nodeType !== Node.ELEMENT_NODE ||
			skipTags.has(node.localName) ||
			node.getAttribute('aria-hidden') === 'true' ||
			node.hasAttribute('inert') ||
			(node.localName === 'input' && node.type === 'hidden')
		)
			return;
		const style = getComputedStyle(node);
		if (style.display === 'none' || style.contentVisibility === 'hidden') return;
		const role = style.visibility === 'visible' ? roleOf(node) : '';
		const name = role ? nameOf(node, role) : '';
		if (role) {
			const disabled = node.matches(':disabled') || node.getAttribute('aria-disabled') === 'true';
			const checked =
				node.checked === true || /^(true|mixed)$/.test(node.getAttribute('aria-checked') ?? '');
			let suffix = (checked ? ' [checked]' : '') + (disabled ? ' [disabled]' : '');
			if (interactive.has(role) && !disabled) {
				const candidate = issued < maxNewRefs ? firstRef + issued : null;
				const ref = register(node, candidate);
				if (ref === candidate && ref !== null) issued++;
				if (ref) suffix += ` [ref=e${ref}]`;
				else truncated = true;
			}
			const value = valueOf(node);
			if (value) suffix += `: ${JSON.stringify(value)}`;
			line(depth, role, name, suffix);
		}
		for (
			let child = node.firstChild;
			child && visited <= 4096 && remaining > 0;
			child = child.nextSibling
		) {
			walk(
				child,
				depth + Number(Boolean(role)),
				name || parentName,
				nesting + 1,
				style.visibility === 'visible'
			);
		}
	}

	pruneRefs();
	if (rootRef === null) {
		line(0, 'document', normalize(document.title));
		if (document.body) walk(document.body, 1, '', 0, true);
	} else {
		const root = state.nodes.get(rootRef);
		if (!root?.isConnected) {
			return JSON.stringify({ url: location.href, text: '', issued: 0, stale: true });
		}
		// The full walk never enters an excluded subtree; neither does a root
		// inside one, so a scope never shows what the whole snapshot hides.
		if (!excludedByAncestor(root)) walk(root, 0, '', 0, true);
	}

	function excludedByAncestor(node) {
		for (let up = parentOf(node); up && up !== document.documentElement; up = parentOf(up)) {
			if (
				skipTags.has(up.localName) ||
				up.getAttribute('aria-hidden') === 'true' ||
				up.hasAttribute('inert')
			) {
				return true;
			}
			const style = getComputedStyle(up);
			if (style.display === 'none' || style.contentVisibility === 'hidden') return true;
		}
		return false;
	}
	if (truncated) lines.push('  - note "Snapshot truncated"\n');
	return JSON.stringify({ url: location.href, text: lines.join(''), issued });
});
