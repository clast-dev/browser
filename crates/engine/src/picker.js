// The element picker's overlay, the same on every engine (#666).
//
// A function expression: `(report) => controller`. Its only contact with an
// engine is `report`, which the engine passes in: it takes one JSON string,
// `{"kind":"pick","x":..,"y":..,"width":..,"height":..,"cx":..,"cy":..}`
// (the picked element's border box, and where a pointer click was, in
// viewport CSS pixels; no `cx`/`cy` for a keyboard click; `in_row` is present
// if the nearest sibling sits alongside it) or `{"kind":"cancel"}`, and
// is called at most once. The controller has `pick(x, y, extend)`, which picks
// what is at that viewport point, `cancel()`, which ends it like Escape does,
// `key(name, extend)`, which navigates or picks, `show(visible)`, which hides
// the highlight for a capture, and `take()`, which returns the picked
// element once (the engine turns it into its own handle) and then forgets it.
//
// The engine keeps a person's presses from the page and calls `pick` instead:
// this script hears of none on a disabled control or in a frame, and a
// listener the page added on `window` before it would run first. Its own
// `click` handler also takes a press that was under way.
//
// The overlay is one fixed-position host with a closed shadow root and no
// pointer events, added when the pick starts and removed when it ends.
// It logs nothing and sets no property on the page.
// Only real input counts: events a page script dispatches are ignored. The
// host element is part of the page's DOM, which an isolated world shares:
// page code can see and remove it (the pick then cancels at the next event).
// The controller, `report` and a weak reference to the last pick live in
// the engine's isolated world, beyond the reach of page scripts.
/* eslint-disable-next-line @typescript-eslint/no-unused-expressions -- evaluated by the engine as an expression */
(report) => {
	const doc = document;
	const win = window;
	const events = [
		// Entering a frame is the last the page hears of the pointer.
		'pointerover',
		'mouseover',
		'pointermove',
		'mousemove',
		'pointerdown',
		'mousedown',
		'pointerup',
		'mouseup',
		'click',
		'dblclick',
		'auxclick',
		'contextmenu',
		'keydown',
		'keyup',
		'scroll',
		'resize',
		'pagehide'
	];

	// Through the prototypes: a form answers `form.shadowRoot` with its
	// control of that name.
	const { get: shadowOf } = Object.getOwnPropertyDescriptor(Element.prototype, 'shadowRoot');
	const rootOf = (el) => Node.prototype.getRootNode.call(el);
	const rectOf = (el) => Element.prototype.getBoundingClientRect.call(el);
	const arrows = {
		ArrowUp: Object.getOwnPropertyDescriptor(Node.prototype, 'parentElement').get,
		ArrowDown: Object.getOwnPropertyDescriptor(Element.prototype, 'firstElementChild').get,
		ArrowLeft: Object.getOwnPropertyDescriptor(Element.prototype, 'previousElementSibling').get,
		ArrowRight: Object.getOwnPropertyDescriptor(Element.prototype, 'nextElementSibling').get
	};

	const host = doc.createElement('div');
	const shadow = host.attachShadow({ mode: 'closed' });
	const box = doc.createElement('div');
	const style = (el, props) => {
		for (const k in props) el.style.setProperty(k, props[k], 'important');
	};
	style(host, {
		all: 'initial',
		position: 'fixed',
		inset: '0',
		width: '0',
		height: '0',
		'pointer-events': 'none',
		'z-index': '2147483647',
		// The popover's own styles (border, padding, margin, overflow,
		// background) are reset by `all`; these keep it a point.
		margin: '0',
		padding: '0',
		border: '0',
		overflow: 'visible'
	});
	style(box, {
		position: 'fixed',
		display: 'none',
		'box-sizing': 'border-box',
		'pointer-events': 'none',
		outline: '2px solid #1a73e8',
		background: 'rgba(26, 115, 232, 0.18)'
	});
	shadow.appendChild(box);

	let hovered = null;
	let picked = null;
	let finished = false;
	let keyboard = false;
	const held = new Set();

	// Above a modal dialog or a fullscreen element: no z-index beats the top
	// layer, a popover shown last is on top of it. Where the engine has no
	// Popover API the host stays an ordinary fixed element.
	const raise = () => {
		if (typeof host.showPopover !== 'function') return;
		try {
			if (host.matches(':popover-open')) host.hidePopover();
			host.showPopover();
		} catch {
			// Not showable (detached): the highlight just stays below.
		}
	};

	const show = () => {
		if (!hovered || !hovered.isConnected) {
			box.style.setProperty('display', 'none', 'important');
			return;
		}
		const r = rectOf(hovered);
		style(box, {
			display: 'block',
			left: r.left + 'px',
			top: r.top + 'px',
			width: r.width + 'px',
			height: r.height + 'px'
		});
	};

	const finish = (message) => {
		if (finished) return;
		finished = true;
		for (const type of events) win.removeEventListener(type, handle, true);
		// The pick can end on keydown. Repeats and releases of its keys
		// still belong to that pick.
		if (held.size) {
			const released = (e) => {
				if (e.type === 'keydown' || e.type === 'keyup') {
					if (e.type === 'keydown' && e.repeat) {
						if (e.isTrusted && held.has(e.code)) swallow(e);
						return;
					}
					if (!e.isTrusted || !held.delete(e.code)) return;
					if (e.type === 'keyup') swallow(e);
					if (held.size) return;
				}
				win.removeEventListener('keydown', released, true);
				win.removeEventListener('keyup', released, true);
				win.removeEventListener('blur', released);
				win.removeEventListener('pagehide', released);
			};
			win.addEventListener('keydown', released, true);
			win.addEventListener('keyup', released, true);
			win.addEventListener('blur', released);
			win.addEventListener('pagehide', released);
		}
		host.remove();
		report(JSON.stringify(message));
	};

	const swallow = (e) => {
		e.preventDefault();
		e.stopImmediatePropagation();
	};

	// The element an event is about: the innermost one the page lets this
	// script see (open shadow roots included, closed ones show their host).
	const under = (e) => {
		const first = e.composedPath()[0];
		if (first instanceof Element) return first;
		return e.target instanceof Element ? e.target : null;
	};

	// What a click at the point hits, as `under` names it.
	const at = (x, y) => {
		let el = Document.prototype.elementFromPoint.call(doc, x, y);
		for (;;) {
			const root = el && shadowOf.call(el);
			const inner = root && root.elementFromPoint(x, y);
			if (!inner || rootOf(inner) !== root) return el;
			el = inner;
		}
	};

	const inRow = (el, rect) => {
		if (!rect.width || !rect.height || el === doc.body || !inBody(el)) return false;
		for (let parent = arrows.ArrowUp.call(el); parent; parent = arrows.ArrowUp.call(el)) {
			let nearest = null;
			let distance = Infinity;
			for (let sibling = arrows.ArrowDown.call(parent); sibling; sibling = arrows.ArrowRight.call(sibling)) {
				if (sibling === el || sibling === host) continue;
				const box = rectOf(sibling);
				if (!box.width || !box.height) continue;
				const dx = Math.max(rect.left - box.right, box.left - rect.right, 0);
				const dy = Math.max(rect.top - box.bottom, box.top - rect.bottom, 0);
				const gap = dx * dx + dy * dy;
				if (gap < distance) {
					distance = gap;
					nearest = box;
				}
			}
			if (nearest) {
				return nearest.top < rect.bottom && nearest.bottom > rect.top &&
					(nearest.right <= rect.left || nearest.left >= rect.right);
			}
			if (parent === doc.body) break;
			el = parent;
		}
		return false;
	};

	// `point` is where a pointer click was, so an engine can name what is
	// there when this script cannot see it (closed shadow roots show only
	// their host). A keyboard click has none.
	const choose = (el, point, extend) => {
		picked = el;
		globalThis.__clastLastPicked = new WeakRef(el);
		const rect = rectOf(el);
		const { x, y, width, height } = rect;
		const message = { kind: 'pick', x, y, width, height };
		if (extend) message.extend = true;
		if (inRow(el, rect)) message.in_row = true;
		if (point) [message.cx, message.cy] = point;
		finish(message);
	};

	const inBody = (el) => {
		if (!el || !doc.body) return false;
		for (let root = rootOf(el); root instanceof ShadowRoot; root = rootOf(el)) {
			el = root.host;
		}
		return el !== host && Node.prototype.contains.call(doc.body, el);
	};

	const keyTarget = (walking) => {
		if (inBody(hovered)) return hovered;
		if (walking) {
			const last = globalThis.__clastLastPicked?.deref();
			if (last !== doc.body && inBody(last)) return last;
		}
		let el = doc.activeElement;
		while (el && shadowOf.call(el)?.activeElement) el = shadowOf.call(el).activeElement;
		if (el !== doc.body && inBody(el)) return el;
		const first = doc.body?.firstElementChild;
		return inBody(first) ? first : null;
	};

	const key = (name, extend) => {
		if (finished) return;
		if (!host.isConnected || name === 'Escape') {
			finish({ kind: 'cancel' });
			return;
		}
		const step = arrows[name];
		const el = keyTarget(step);
		if (name === 'Enter') choose(el || doc.documentElement, null, extend);
		else if (el && step) {
			keyboard = true;
			const next = step.call(el);
			hovered = inBody(next) ? next : el;
			Element.prototype.scrollIntoView.call(hovered, {
				block: 'nearest', inline: 'nearest', behavior: 'instant'
			});
			raise();
			show();
		}
	};

	const handle = (e) => {
		// A page script that removed the host ended the highlight; end the
		// pick too, rather than keep taking its clicks unseen.
		if (!host.isConnected) {
			finish({ kind: 'cancel' });
			return;
		}
		if (!e.isTrusted) return;
		// The document is leaving, possibly into a back-forward cache where
		// its DOM and listeners outlive this world: clean up while it runs.
		if (e.type === 'pagehide') {
			finish({ kind: 'cancel' });
			return;
		}
		switch (e.type) {
			case 'scroll':
			case 'resize':
				show();
				return;
			case 'pointerover':
			case 'mouseover':
				if (keyboard) return;
				// fall through
			case 'pointermove':
			case 'mousemove':
				{
					const el = under(e);
					if (el) {
						keyboard = false;
						// A top-layer element may have opened since.
						if (el !== hovered) raise();
						hovered = el;
						show();
					}
				}
				return;
			case 'keydown': {
				if (e.isComposing || e.keyCode === 229) return;
				if (e.key !== 'Escape' &&
					(e.altKey || e.ctrlKey || e.metaKey || (!arrows[e.key] && e.key !== 'Enter'))) return;
				swallow(e);
				held.add(e.code);
				if (!e.repeat || e.key !== 'Enter') key(e.key, e.shiftKey);
				return;
			}
			case 'keyup':
				if (held.delete(e.code)) swallow(e);
				return;
			case 'click': {
				swallow(e);
				const el = under(e) || hovered;
				if (el) choose(el, e.detail > 0 && [e.clientX, e.clientY], e.shiftKey);
				return;
			}
			default:
				// The rest of a press the pick consumes.
				swallow(e);
		}
	};

	for (const type of events) win.addEventListener(type, handle, true);
	host.setAttribute('popover', 'manual');
	doc.documentElement.appendChild(host);
	raise();

	return {
		key,
		// Always ends the pick: a click no element is under picks the page.
		pick: (x, y, extend) => {
			if (finished) return;
			const el = at(x, y) || doc.documentElement;
			if (host.isConnected && el) choose(el, [x, y], extend);
			else finish({ kind: 'cancel' });
		},
		cancel: () => finish({ kind: 'cancel' }),
		show: (visible) =>
			box.style.setProperty('visibility', visible ? 'visible' : 'hidden', 'important'),
		take: () => {
			const el = picked;
			picked = null;
			return el;
		}
	};
};
