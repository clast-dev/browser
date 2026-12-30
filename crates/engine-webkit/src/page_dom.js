// Main-frame light DOM projection, not WebKit's platform accessibility tree.
// All state lives in the isolated content world and never appears in the DOM.
// page.rs evaluates this file as a function expression and calls it.
// eslint-disable-next-line @typescript-eslint/no-unused-expressions
(function (operation, argument) {
	const maxNewRefs = 512;
	const maxRefs = 2048;
	// Whether a text read since this was last reset is only the start of one:
	// it can end inside a password, which the app then looks for.
	let cut = false;
	const clip = (value) => {
		cut ||= value.length > 256;
		return value.slice(0, 256);
	};
	const normalize = (value) =>
		clip(value ?? '')
			.replace(/\s+/g, ' ')
			.trim();
	const state = (globalThis.__clastPage ??= {
		ids: new WeakMap(),
		nodes: new Map()
	});
	const isPassword = (node) => node instanceof HTMLInputElement && node.type === 'password';
	const markPassword = (node) => {
		if (isPassword(node)) (state.passwords ??= new WeakSet()).add(node);
	};
	if (!state.listening) {
		state.listening = true;
		for (const type of ['focus', 'pointerdown', 'keydown', 'beforeinput', 'input', 'paste']) {
			addEventListener(type, (event) => markPassword(event.composedPath()[0]), true);
		}
		// A back/forward-cache restore can revive both this global and its nodes.
		const clear = () => {
			state.ids = new WeakMap();
			state.nodes.clear();
			state.stopMarkers?.();
			state.recordingPointer?.stop();
			// What upload.rs keeps of an upload the navigation cut short.
			delete globalThis.__clastUpload;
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

	// A username or email field of a saved-login fill: one that says it takes
	// a username or email (autocomplete), an email input, a text or tel input
	// in a form that also has a password field, or a text or tel input whose
	// name, id or autocomplete hint reads like an identifier. A search box or
	// comment field is none. The sign-in bridge applies the same test.
	const isIdentifier = (node) => {
		if (!(node instanceof HTMLInputElement) || node.disabled) return false;
		if (/\b(username|email)\b/.test(node.autocomplete)) return node.type !== 'password' && node.type !== 'hidden';
		if (node.type === 'email') return true;
		if (node.type !== 'text' && node.type !== 'tel') return false;
		const form = node.form ?? node.closest('form');
		if (form?.querySelector('input[type=password]')) return true;
		return /user|login|email|account|identifier/i.test(`${node.name} ${node.id} ${node.autocomplete}`);
	};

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
			style.willChange.split(',').some(key =>
				/^(transform|perspective|filter|backdrop-filter|scale|translate|rotate)$/.test(key.trim())) ||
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

	function isShown(node) {
		if (node.checkVisibility) {
			return node.checkVisibility({ opacityProperty: true, visibilityProperty: true });
		}
		const style = getComputedStyle(node);
		return style.visibility === 'visible' && style.opacity !== '0';
	}

	// An enclosing rectangle would also show the page between fragments or
	// around a rotated or projected box.
	function isRecordingRectangle(node) {
		if (node.getClientRects().length !== 1) return false;
		for (let element = node; element; element = parentOf(element)) {
			const style = getComputedStyle(element);
			if (
				(style.rotate && style.rotate !== 'none') ||
				style.perspective !== 'none' ||
				(style.offsetPath && style.offsetPath !== 'none')
			) return false;
			if (style.transform === 'none') continue;
			const transform = new DOMMatrixReadOnly(style.transform);
			if (!transform.is2D || transform.b || transform.c) return false;
		}
		return true;
	}

	// The focused element, inside open shadow roots too: from the document,
	// a focused shadow control shows as its host.
	function focused() {
		let active = document.activeElement;
		while (active?.shadowRoot?.activeElement) active = active.shadowRoot.activeElement;
		return active;
	}

	function register(node, candidate) {
		const existing = state.ids.get(node);
		if (existing) return existing;
		if (!candidate || state.nodes.size >= maxRefs) return null;
		state.ids.set(node, candidate);
		state.nodes.set(candidate, node);
		return candidate;
	}

	// Retain one point while the sampler keeps renewing the listeners.
	function samplePointer() {
		const idle = 2000;
		const now = performance.now();
		if (state.recordingPointer?.until <= now) state.recordingPointer.stop();
		if (!state.recordingPointer) {
			const controller = new AbortController();
			const pointer = {
				point: null,
				clickedAt: -Infinity,
				stop() {
					controller.abort();
					clearTimeout(pointer.timer);
					delete state.recordingPointer;
				},
				clear() {
					pointer.point = null;
					pointer.clickedAt = -Infinity;
				},
				update(x, y, down, clicked) {
					const time = performance.now();
					if (time >= pointer.until) return;
					pointer.point = [x, y, down];
					if (clicked) pointer.clickedAt = time;
				}
			};
			const options = { capture: true, passive: true, signal: controller.signal };
			const track = (event) => {
				const type = event.type;
				if (!event.isTrusted || (type === 'click' ? !event.detail : !event.isPrimary)) return;
				if (type === 'pointerout' || type === 'pointercancel') {
					if (type === 'pointercancel' || !event.relatedTarget) pointer.clear();
					return;
				}
				pointer.update(event.clientX, event.clientY, !!event.buttons, type === 'click');
			};
			for (const type of ['pointermove', 'pointerdown', 'pointerup', 'pointerout', 'pointercancel', 'click']) {
				addEventListener(type, track, options);
			}
			addEventListener(
				'blur',
				(event) => {
					if (event.isTrusted && event.target === window) pointer.clear();
				},
				options
			);
			state.recordingPointer = pointer;
		}
		const pointer = state.recordingPointer;
		clearTimeout(pointer.timer);
		pointer.until = now + idle;
		pointer.timer = setTimeout(pointer.stop, idle);
		if (!pointer.point) return null;
		const [x, y, down] = pointer.point;
		return [x, y, down || now - pointer.clickedAt < 250 ? 1 : 0];
	}

	if (operation === 'recording_box') {
		const [number, measure, sampling] = argument;
		const node = state.nodes.get(number);
		if (node?.ownerDocument !== document) return JSON.stringify({ status: 'stale' });
		const measured = measure(node, false);
		if (measured.status !== 'ok') return JSON.stringify(measured);
		if (!isShown(node)) return JSON.stringify({ status: 'offscreen' });
		if (!isRecordingRectangle(node)) {
			return JSON.stringify({
				status: 'unsupported',
				reason: 'this element does not have a rectangular box in the main viewport'
			});
		}
		const root = document.documentElement;
		const view = visualViewport;
		const visible = visibleArea(node, [
			view.offsetLeft,
			view.offsetTop,
			Math.min(root.clientWidth, view.offsetLeft + view.width),
			Math.min(root.clientHeight, view.offsetTop + view.height)
		]);
		const [x, y, width, height] = measured.frame.rect;
		if (!visible || visible[0] > x || visible[1] > y || visible[2] < x + width || visible[3] < y + height) {
			return JSON.stringify({ status: 'offscreen' });
		}
		return JSON.stringify({ ...measured, pointer: sampling ? samplePointer() : null });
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
	if (operation === 'held') return heldNow();
	if (operation === 'visible') {
		const node = state.nodes.get(argument);
		if (!node) return JSON.stringify({ status: 'stale' });
		const box = node.getBoundingClientRect();
		const visible = node.isConnected && box.width >= 1 && box.height >= 1 && isShown(node);
		return JSON.stringify({ status: 'ok', visible });
	}

	if (operation === 'overlay_nodes') {
		return argument.map((ref) => state.nodes.get(ref));
	}

	if (operation === 'markers') {
		state.stopMarkers?.();
		const [generation, targets] = argument;
		const anchors = new Map();
		let lastOutlined;
		for (const [note, ref, outline, reveal] of targets) {
			if (outline) lastOutlined = note;
			const node = state.nodes.get(ref);
			if (!node?.isConnected) continue;
			anchors.set(note, { node, outline });
			// Instant, like instantScroll, so measure() below sees the new position.
			if (reveal) node.scrollIntoView({ ...instantScroll, block: 'center' });
		}
		const measure = () => {
			const hidden = [];
			const badges = [];
			const outlines = [];
			let outline = null;
			const viewport = visualViewport;
			const width = viewport?.width ?? innerWidth;
			const height = viewport?.height ?? innerHeight;
			const offsetX = viewport?.offsetLeft ?? 0;
			const offsetY = viewport?.offsetTop ?? 0;
			const scale = viewport?.scale ?? 1;
			for (const [note, { node, outline: outlined }] of anchors) {
				if (!node.isConnected) {
					anchors.delete(note);
					sizes.unobserve(node);
					continue;
				}
				const area = visibleArea(node, [offsetX, offsetY, offsetX + width, offsetY + height]);
				const shown = area && getComputedStyle(node).visibility === 'visible';
				if (shown && outlined) {
					const rect = [
						(area[0] - offsetX) * scale,
						(area[1] - offsetY) * scale,
						(area[2] - area[0]) * scale,
						(area[3] - area[1]) * scale
					];
					outlines.push(rect);
					if (note === lastOutlined) outline = rect;
				}
				if (note === '') continue;
				if (!shown) {
					hidden.push(note);
				} else {
					const [left, top, , bottom] = area;
					badges.push([
						note,
						(left - offsetX) * scale,
						(top - offsetY) * scale,
						(bottom - offsetY) * scale
					]);
				}
			}
			return JSON.stringify({ generation, hidden, badges, outline, outlines });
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
					[...anchors.values()].some(({ node }) => target.contains(node))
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
		for (const { node } of anchors.values()) sizes.observe(node, { box: 'border-box' });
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
		markPassword(node);
		// A password field's value never leaves the page, also when the page
		// cancelled the edit and the field still holds the person's password,
		// or made the field a text field since fill selected it.
		if (isPassword(node) || state.passwords?.has(node)) {
			return JSON.stringify({ status: 'ok', value: '' });
		}
		if (!node.isContentEditable) return JSON.stringify({ status: 'ok', value: String(node.value) });
		const placeholder = node.textContent === '' && node.querySelectorAll('br').length <= 1;
		const text = placeholder ? '' : node.innerText;
		return JSON.stringify({ status: 'ok', value: text });
	}
	if (operation === 'bind_login') {
		// Hands a password, username or email field of the top document to the
		// sign-in bridge, which holds it for a saved-login fill: the bridge's
		// world only gets DOM nodes through an event, named with a nonce the
		// page never sees.
		const [ref, nonce] = argument;
		const node = state.nodes.get(ref);
		if (!node?.isConnected) return JSON.stringify({ status: 'stale' });
		if (!(isPassword(node) || isIdentifier(node)) || node.getRootNode() !== document) {
			return JSON.stringify({
				status: 'rejected',
				reason: 'element is not a password, username or email field of the page'
			});
		}
		markPassword(node);
		node.dispatchEvent(new Event(`clast-bind-${nonce}`));
		return JSON.stringify({ status: 'ok' });
	}
	if (operation === 'paste') {
		// As the Chromium engine's PASTE_EVENT: a cancelable `paste` event
		// carrying the text, sent to the focused element, inside open shadow
		// roots too. page.rs inserts the text natively unless it is cancelled.
		const target = focused() ?? document.body ?? document.documentElement;
		markPassword(target);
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
	if (operation === 'select_focus') {
		// Only the focus select_option starts with, so its handlers' dialogs
		// are seen before the option is chosen.
		const node = state.nodes.get(argument[0]);
		if (!node?.isConnected) return JSON.stringify({ status: 'stale' });
		node.focus({ preventScroll: true });
		return JSON.stringify({ status: 'ok' });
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
		if (focused() !== node) return fail('the select cannot take focus');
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
		operation === 'reach' ||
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
		// Page handlers can change the input type during scroll or focus.
		markPassword(node);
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
		// Inside in the flat tree: text slotted into a button's shadow root is
		// part of the button though `contains` says otherwise (#920).
		let inside = false;
		for (let up = hit; up && !inside; up = parentOf(up)) inside = up === node;
		if (!inside) {
			return JSON.stringify({
				status: 'rejected',
				reason: 'element is covered by another element'
			});
		}
		node.focus?.({ preventScroll: true });
		markPassword(node);
		if (operation === 'reach') return JSON.stringify({ status: 'ok' });
		if (operation === 'click') {
			// The agent's explicit click is delivered as an untrusted DOM event,
			// so report the point here, before the page handles the click.
			state.recordingPointer?.update((left + right) / 2, (top + bottom) / 2, false, true);
			// The modifiers `key_down` holds, which click() cannot carry.
			const held = argument[1];
			// SVG and MathML elements have no click().
			if (node.click && !held) node.click();
			else {
				const event = { bubbles: true, cancelable: true, composed: true, ...held };
				node.dispatchEvent(new MouseEvent('click', event));
			}
			return JSON.stringify({ status: 'ok' });
		}
		if (focused() !== node) {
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
		return JSON.stringify({
			fits: fits ? [performance.timeOrigin, location.href, innerWidth, innerHeight] : null,
			width: root?.scrollWidth ?? 0,
			height: root?.scrollHeight ?? 0
		});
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
		// The rendered text in flat-tree order, as the snapshot walk reads it: a
		// slot gives its assigned nodes, not its fallback. Every node counts
		// toward the bound, so scanning has one even in an empty subtree. The
		// subtrees the snapshot walk skips are skipped, so a name never carries
		// script, style or hidden text.
		let value = '';
		let budget = 64;
		const hidden = (element) => {
			if (
				skipTags.has(element.localName) ||
				element.getAttribute('aria-hidden') === 'true' ||
				element.hasAttribute('inert')
			) {
				return true;
			}
			const style = getComputedStyle(element);
			return (
				style.display === 'none' ||
				style.contentVisibility === 'hidden' ||
				style.visibility !== 'visible'
			);
		};
		const visit = (node) => {
			const summary = foldedSummary(node);
			const children = summary === undefined ? flatChildren(node) : summary ? [summary] : [];
			for (const child of children) {
				if (budget-- <= 0 || value.length >= 256) {
					// A word can go on in this node.
					cut = true;
					return;
				}
				if (child.nodeType === Node.TEXT_NODE) {
					value += child.substringData(0, 256 - value.length);
				} else if (child.nodeType === Node.ELEMENT_NODE && !hidden(child)) {
					visit(child);
				}
			}
		};
		visit(root);
		cut ||= value.length >= 256;
		return normalize(value);
	}

	function nameOf(node, role) {
		const labelledBy = (node.getAttribute('aria-labelledby') ?? '').slice(0, 256).trim();
		// Ids resolve in the node's own tree: a shadow root's, or the document.
		const scope = node.getRootNode();
		const ids = scope.getElementById ? scope : document;
		const referenced = labelledBy
			.split(/\s+/, 8)
			.map((id) => {
				const label = id && ids.getElementById(id);
				return label ? textOf(label) : '';
			})
			.join(' ');
		const direct = normalize(referenced) || normalize(node.getAttribute('aria-label'));
		if (direct) return direct;
		const label = ['input', 'select', 'textarea', 'button'].includes(node.localName)
			? node.labels?.item(0)
			: null;
		if (label) return textOf(label);
		// A fieldset is named by its legend, as in the accessibility tree.
		if (node.localName === 'fieldset') {
			const legend = [...node.children].find((child) => child.localName === 'legend');
			if (legend) return textOf(legend);
		}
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

	const [firstRef, rootRef, showRevealedPasswords] = argument;
	let issued = 0;
	let visited = 0;
	let truncated = false;
	let remaining = 64 * 1024;
	const lines = [];
	const cutTexts = [];
	// The live form value, which the DOM's attributes do not reflect.
	function valueOf(node) {
		markPassword(node);
		if (isPassword(node) || (!showRevealedPasswords && state.passwords?.has(node))) {
			return '[secret]';
		}
		if (node instanceof HTMLSelectElement) {
			return normalize([...node.selectedOptions].map((option) => option.label).join(', '));
		}
		if (node instanceof HTMLTextAreaElement) return clip(node.value);
		if (
			node instanceof HTMLInputElement &&
			!/^(button|checkbox|file|hidden|image|password|radio|reset|submit)$/.test(node.type)
		) {
			return clip(node.value);
		}
		return '';
	}

	// What the page's password fields hold now, for the app to hide elsewhere:
	// no more than it keeps for a tab. All of the page, as a part of it can
	// show what a field outside it holds.
	function heldNow() {
		const held = new Set();
		let room = 1 << 20;
		const roots = [document];
		for (const root of roots) {
			for (const node of root.querySelectorAll('input')) {
				markPassword(node);
				if (!state.passwords?.has(node) || !node.value) continue;
				const value = node.value.slice(0, 65536);
				if (held.has(value)) continue;
				room -= value.length;
				if (room < 0 || held.size === 256) return [...held];
				held.add(value);
			}
			const walk = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
			while (walk.nextNode()) {
				const inner = walk.currentNode.shadowRoot;
				if (inner && inner instanceof ShadowRoot) roots.push(inner);
			}
		}
		return [...held];
	}

	// `cuts` are the strings of the line that were cut off, by their place in it.
	function line(depth, role, name, suffix = '', cuts = cut ? [0] : []) {
		const value = `${'  '.repeat(depth)}- ${role}${name ? ` ${JSON.stringify(name)}` : ''}${suffix}\n`;
		remaining -= value.length;
		if (remaining >= 0) {
			for (const at of cuts) cutTexts.push([lines.length, at]);
			lines.push(value);
		} else truncated = true;
	}

	// A closed <details> renders only its summary; the rest keeps its own
	// computed display, so the style checks below cannot tell (#920).
	// For a closed <details>, the one child still shown (its summary, or null
	// when it has none); undefined for any other node.
	function foldedSummary(parent) {
		if (!(parent instanceof HTMLDetailsElement) || parent.open) return undefined;
		return parent.querySelector(':scope > summary');
	}

	// The flat-tree children, as rendered and as Chromium's accessibility tree
	// reads them: an open shadow root's contents instead of the host's light
	// children, and a slot's assigned nodes, or its fallback when it has
	// none. A closed shadow root is out of reach; its host shows as empty.
	function flatChildren(node) {
		if (node.shadowRoot) return node.shadowRoot.childNodes;
		if (node instanceof HTMLSlotElement) {
			const assigned = node.assignedNodes();
			if (assigned.length) return assigned;
		}
		return node.childNodes;
	}

	function walk(node, depth, parentName, nesting, visible) {
		if (++visited > 4096 || nesting > 64) {
			truncated = true;
			return;
		}
		if (node.nodeType === Node.TEXT_NODE) {
			cut = node.length > 256;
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
		const shown = style.visibility === 'visible';
		// Only the attribute counts: links and images are draggable without it.
		const draggable = shown && node.getAttribute('draggable')?.toLowerCase() === 'true';
		// A plain one is a group, as in Chromium's accessibility tree.
		const role = (shown && roleOf(node)) || (draggable ? 'group' : '');
		cut = false;
		// Named by its text if by nothing else, to tell one card from the next.
		const name = role ? nameOf(node, role) || (draggable ? textOf(node) : '') : '';
		const cuts = name && cut ? [0] : [];
		if (role) {
			const disabled = node.matches(':disabled') || node.getAttribute('aria-disabled') === 'true';
			const checked =
				node.checked === true || /^(true|mixed)$/.test(node.getAttribute('aria-checked') ?? '');
			let suffix = (checked ? ' [checked]' : '') + (disabled ? ' [disabled]' : '');
			if (draggable) suffix += ' [draggable]';
			// A disabled element can still be dragged; a click on it is refused.
			if (draggable || (interactive.has(role) && !disabled)) {
				const candidate = issued < maxNewRefs ? firstRef + issued : null;
				const ref = register(node, candidate);
				if (ref === candidate && ref !== null) issued++;
				if (ref) suffix += ` [ref=e${ref}]`;
				else truncated = true;
			}
			cut = false;
			const value = valueOf(node);
			if (value) suffix += `: ${JSON.stringify(value)}`;
			if (value && cut) cuts.push(name ? 1 : 0);
			line(depth, role, name, suffix, cuts);
		}
		// A closed <details> walks only its summary, without visiting each
		// hidden sibling first, so a huge closed disclosure stays in budget.
		const summary = foldedSummary(node);
		const children = summary === undefined ? flatChildren(node) : summary ? [summary] : [];
		for (const child of children) {
			// With exactly 0 left nothing is missing yet: the next line says so.
			if (visited > 4096 || remaining < 0) break;
			walk(
				child,
				depth + Number(Boolean(role)),
				name || parentName,
				nesting + 1,
				shown
			);
		}
	}

	pruneRefs();
	if (rootRef === null) {
		cut = false;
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
		for (
			let below = node, up = parentOf(node);
			up && up !== document.documentElement;
			below = up, up = parentOf(up)
		) {
			const summary = foldedSummary(up);
			if (
				(summary !== undefined && below !== summary) ||
				// Not rendered under `up`: a light child no slot takes, or a
				// slot's fallback while nodes are assigned to it.
				!Array.prototype.includes.call(flatChildren(up), below) ||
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
	return JSON.stringify({
		url: location.href,
		text: lines.join(''),
		issued,
		cut: cutTexts,
		held: showRevealedPasswords ? [] : heldNow()
	});
});
