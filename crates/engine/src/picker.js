// The element picker's overlay, the same on every engine (#666).
//
// A function expression: `(report) => controller`. Its only contact with an
// engine is `report`, which the engine passes in: it takes one JSON string,
// `{"kind":"pick","x":..,"y":..,"width":..,"height":..,"cx":..,"cy":..}`
// (the picked element's border box, and where a pointer click was, in
// viewport CSS pixels; no `cx`/`cy` for a keyboard click) or `{"kind":"cancel"}`, and
// is called at most once. The controller has `pick(x, y)`, which picks what is
// at that viewport point, `cancel()`, which ends the pick like Escape does,
// `show(visible)`, which hides the highlight for a capture, and `take()`, which returns the picked element once (the engine turns it
// into its own handle) and then forgets it.
//
// The engine keeps a person's presses from the page and calls `pick` instead:
// this script hears of none on a disabled control or in a frame, and a
// listener the page added on `window` before it would run first. Its own
// `click` handler is for the keyboard, and for a press that was under way.
//
// The overlay is one fixed-position host with a closed shadow root and no
// pointer events, added when the pick starts and removed, with every
// listener, when it ends. It logs nothing and sets no property on the page.
// Only real input counts: events a page script dispatches are ignored. The
// host element is part of the page's DOM, which an isolated world shares:
// page code can see and remove it (the pick then cancels at the next event).
// What it cannot reach is the controller and `report`.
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
		'scroll',
		'resize',
		'pagehide'
	];

	// Through the prototypes: a form answers `form.shadowRoot` with its
	// control of that name.
	const { get: shadowOf } = Object.getOwnPropertyDescriptor(Element.prototype, 'shadowRoot');
	const rootOf = (el) => Node.prototype.getRootNode.call(el);
	const rectOf = (el) => Element.prototype.getBoundingClientRect.call(el);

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

	// `point` is where a pointer click was, so an engine can name what is
	// there when this script cannot see it (closed shadow roots show only
	// their host). A keyboard click has none.
	const choose = (el, point) => {
		picked = el;
		const { x, y, width, height } = rectOf(el);
		const message = { kind: 'pick', x, y, width, height };
		if (point) [message.cx, message.cy] = point;
		finish(message);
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
			case 'pointermove':
			case 'mousemove':
				{
					const el = under(e);
					if (el) {
						// A top-layer element may have opened since.
						if (el !== hovered) raise();
						hovered = el;
						show();
					}
				}
				return;
			case 'keydown':
				if (e.key === 'Escape') {
					swallow(e);
					finish({ kind: 'cancel' });
				}
				return;
			case 'click': {
				swallow(e);
				const el = under(e) || hovered;
				if (el) choose(el, e.detail > 0 && [e.clientX, e.clientY]);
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
		// Always ends the pick: a click no element is under picks the page.
		pick: (x, y) => {
			if (finished) return;
			const el = at(x, y) || doc.documentElement;
			if (host.isConnected && el) choose(el, [x, y]);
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
