// Runs in the engine's isolated world. The caller resolves the refs here.
// eslint-disable-next-line @typescript-eslint/no-unused-expressions
(function (layer, items, ...nodes) {
	const placement = { drawn: [], hidden: [], missing: [] };
	// Through the prototypes: a form answers `form.parentElement` with its
	// control of that name, and a walk up would go round in it for ever.
	const getter = (proto, name) => {
		const { get } = Object.getOwnPropertyDescriptor(proto, name);
		return (node) => get.call(node);
	};
	const slotOf = getter(Element.prototype, 'assignedSlot');
	const parentElementOf = getter(Node.prototype, 'parentElement');
	const isConnected = getter(Node.prototype, 'isConnected');
	const rootOf = (node) => Node.prototype.getRootNode.call(node);
	const parentOf = (element) =>
		slotOf(element) ?? parentElementOf(element) ?? rootOf(element).host;
	const topLayer = [':modal', ':popover-open', ':fullscreen'].filter((selector) =>
		CSS.supports(`selector(${selector})`)
	);
	const inTopLayer = (element) => topLayer.some((selector) => element.matches(selector));
	let state = globalThis.__clastOverlay;
	if (state && !state.host.isConnected) {
		state.stop();
		state = undefined;
	}
	if (items.length && !state) {
		const host = document.createElement('div');
		host.setAttribute('aria-hidden', 'true');
		host.setAttribute('popover', 'manual');
		host.style.cssText =
			'all: initial !important; position: fixed !important; inset: 0 !important;' +
			'margin: 0 !important; padding: 0 !important; border: 0 !important;' +
			'z-index: 2147483647 !important; pointer-events: none !important;';
		const root = host.attachShadow({ mode: 'closed' });
		const layers = new Map();
		const events = new AbortController();
		let scrollAncestors = new Set();
		let trees = new Set();
		let frame;
		let raisePending = false;
		let ancestorsChanged = false;
		function schedule() {
			if (frame === undefined) frame = requestAnimationFrame(follow);
		}
		function raise() {
			// A manual popover shown last paints above the page's top layer.
			if (typeof host.showPopover !== 'function' || !host.isConnected) return;
			try {
				if (host.matches(':popover-open')) host.hidePopover();
				host.showPopover();
			} catch {
				// The page can detach the host or change its popover attribute.
			}
		}
		function scheduleRaise() {
			raisePending = true;
			schedule();
		}
		function opening(event) {
			if (event.target !== host && event.newState === 'open') scheduleRaise();
		}
		function follow() {
			frame = undefined;
			// The page can take the host out; the next set draws a new one.
			if (!host.isConnected) return;
			if (ancestorsChanged) watchTargets();
			if (raisePending) {
				raisePending = false;
				raise();
			}
			for (const marks of layers.values()) {
				marks.forEach(position);
				placeBadges(marks);
			}
			if (document.getAnimations().some((animation) => animation.playState === 'running')) {
				schedule();
			}
		}
		const sizes = new ResizeObserver(schedule);
		const changes = new MutationObserver((records) => {
			ancestorsChanged ||= records.some((record) =>
				record.type === 'childList' || record.attributeName === 'slot' ||
				(record.attributeName === 'name' && record.target.localName === 'slot')
			);
			// Some engines open a modal without dispatching beforetoggle.
			if (records.some(({ attributeName, target }) =>
				attributeName === 'open' && target.localName === 'dialog' && inTopLayer(target)
			)) {
				scheduleRaise();
			}
			schedule();
		});
		function watchTargets() {
			ancestorsChanged = false;
			const ancestors = new Set();
			const roots = new Set([document]);
			for (const marks of layers.values()) {
				for (const { node } of marks) {
					if (!isConnected(node)) continue;
					for (let element = node; element; element = parentOf(element)) {
						const tree = rootOf(element);
						if (tree instanceof ShadowRoot) roots.add(tree);
						// Element scroll does not cross a shadow boundary.
						if (element !== node) ancestors.add(element);
					}
				}
			}
			for (const element of scrollAncestors) {
				if (!ancestors.has(element)) element.removeEventListener('scroll', schedule);
			}
			for (const element of ancestors) {
				if (!scrollAncestors.has(element)) element.addEventListener('scroll', schedule, { passive: true });
			}
			scrollAncestors = ancestors;
			if (roots.size === trees.size && [...roots].every((tree) => trees.has(tree))) return;
			changes.disconnect();
			for (const tree of trees) tree.removeEventListener('beforetoggle', opening, true);
			for (const tree of roots) {
				changes.observe(tree, { subtree: true, childList: true, attributes: true, characterData: true });
				tree.addEventListener('beforetoggle', opening, true);
			}
			trees = roots;
		}
		for (const type of ['scroll', 'resize', 'transitionrun', 'animationstart']) {
			addEventListener(type, schedule, { capture: true, passive: true, signal: events.signal });
		}
		document.addEventListener('fullscreenchange', scheduleRaise, { signal: events.signal });
		visualViewport?.addEventListener('resize', schedule, { signal: events.signal });
		visualViewport?.addEventListener('scroll', schedule, { signal: events.signal });
		// Some moves fire no event: a script animation (`element.animate`)
		// started while the marks were settled, or a transform set from
		// script. A slow sweep catches them.
		const sweep = setInterval(schedule, 500);
		function stop() {
			events.abort();
			clearInterval(sweep);
			cancelAnimationFrame(frame);
			sizes.disconnect();
			changes.disconnect();
			for (const tree of trees) tree.removeEventListener('beforetoggle', opening, true);
			for (const element of scrollAncestors) element.removeEventListener('scroll', schedule);
			host.remove();
			delete globalThis.__clastOverlay;
		}
		addEventListener('pagehide', (event) => {
			if (event.isTrusted) stop();
		}, { capture: true, signal: events.signal });
		addEventListener('pageshow', (event) => {
			if (event.isTrusted && event.persisted) stop();
		}, { capture: true, signal: events.signal });
		document.documentElement.append(host);
		raise();
		state = globalThis.__clastOverlay = { host, layers, root, sizes, watchTargets, schedule, stop };
	}
	if (!state) return placement;

	function containsFixed(style) {
		return (
			['transform', 'perspective', 'filter', 'backdropFilter', 'scale', 'translate', 'rotate']
				.some((key) => style[key] && style[key] !== 'none') ||
			style.willChange.split(',').some((key) =>
				/^(transform|perspective|filter|backdrop-filter|scale|translate|rotate)$/.test(key.trim())
			) ||
			/paint|layout|strict|content/.test(style.contain) ||
			style.contentVisibility === 'auto'
		);
	}

	function position(mark) {
		const { node, box } = mark;
		const bounds = node.getBoundingClientRect();
		const viewport = visualViewport;
		const x = viewport?.offsetLeft ?? 0;
		const y = viewport?.offsetTop ?? 0;
		let left = Math.max(x, bounds.left);
		let top = Math.max(y, bounds.top);
		let right = Math.min(x + (viewport?.width ?? innerWidth), bounds.right);
		let bottom = Math.min(y + (viewport?.height ?? innerHeight), bounds.bottom);
		const nodeStyle = getComputedStyle(node);
		let positioned = nodeStyle.position;
		// Positioned boxes can escape overflow outside their containing-block
		// chain. A top-layer element escapes clipping by its ancestors.
		for (
			let ancestor = inTopLayer(node) ? null : parentOf(node);
			ancestor && ancestor !== document.body && ancestor !== document.documentElement &&
				right > left && bottom > top;
			ancestor = inTopLayer(ancestor) ? null : parentOf(ancestor)
		) {
			const style = getComputedStyle(ancestor);
			if (style.display === 'contents') continue;
			const escapes = positioned === 'fixed' ||
				(positioned === 'absolute' && style.position === 'static');
			if (escapes && !containsFixed(style)) continue;
			positioned = style.position;
			const { overflowX, overflowY } = style;
			if (style.display === 'inline' || (overflowX === 'visible' && overflowY === 'visible')) continue;
			const clip = ancestor.getBoundingClientRect();
			const scaleX = ancestor.offsetWidth ? clip.width / ancestor.offsetWidth : 1;
			const scaleY = ancestor.offsetHeight ? clip.height / ancestor.offsetHeight : 1;
			const clipLeft = clip.left + ancestor.clientLeft * scaleX;
			const clipTop = clip.top + ancestor.clientTop * scaleY;
			if (overflowX !== 'visible') {
				left = Math.max(left, clipLeft);
				right = Math.min(right, clipLeft + ancestor.clientWidth * scaleX);
			}
			if (overflowY !== 'visible') {
				top = Math.max(top, clipTop);
				bottom = Math.min(bottom, clipTop + ancestor.clientHeight * scaleY);
			}
		}
		const visible =
			isConnected(node) && right > left && bottom > top &&
			nodeStyle.visibility === 'visible' &&
			(node.checkVisibility?.({ checkOpacity: true }) ?? Number(nodeStyle.opacity) > 0);
		box.hidden = !visible;
		if (visible) {
			box.style.left = `${left}px`;
			box.style.top = `${top}px`;
			box.style.width = `${right - left}px`;
			box.style.height = `${bottom - top}px`;
			mark.area = [left, top, bottom];
		}
		return visible;
	}

	// Above its element, or else below it, so that its text stays readable, and
	// in the first free place there: the badges of a layer never meet while the
	// viewport has room. Those of another layer may be hidden for a capture.
	// WebKit's native badges follow this too: `badge_origin` in `markers.rs`.
	function placeBadges(marks) {
		const viewport = visualViewport;
		const start = viewport?.offsetLeft ?? 0;
		const ceiling = viewport?.offsetTop ?? 0;
		const end = start + (viewport?.width ?? innerWidth);
		const floor = ceiling + (viewport?.height ?? innerHeight);
		const shown = marks.filter(({ box, label }) => label && !box.hidden);
		// Marks that stay where they are cost nothing while the page animates.
		const areas = shown.flatMap((mark) => [marks.indexOf(mark), ...mark.area]);
		const layout = [start, ceiling, end, floor, ...areas].join();
		if (marks.layout === layout) return;
		for (const mark of shown) mark.size ??= mark.label.getBoundingClientRect();
		// Without a box, as when the page hides the host, there is no row to try.
		if (shown.some(({ size }) => !size.width || !size.height)) {
			for (const mark of shown) mark.size = undefined;
			return;
		}
		marks.layout = layout;
		const placed = [];
		for (const { box, label, area, size } of shown) {
			const { width, height } = size;
			const [areaLeft, areaTop, areaBottom] = area;
			const first = Math.max(start, Math.min(areaLeft, end - width));
			const rows = [];
			for (let y = areaTop - height; y >= ceiling; y -= height) rows.push(y);
			for (let y = areaBottom; y + height <= floor; y += height) rows.push(y);
			// An element as tall as the viewport leaves only its own room.
			for (let y = areaTop; y + height <= floor; y += height) rows.push(y);
			let left = first;
			let top = areaTop;
			search: for (const y of rows) {
				const row = placed.filter((other) => y < other.top + other.height && other.top < y + height);
				for (const forward of [true, false]) {
					let x = first;
					const meets = (other) => x < other.left + other.width && other.left < x + width;
					for (let other; (other = row.find(meets)); ) {
						x = forward ? other.left + other.width + 2 : other.left - width - 2;
					}
					if (x >= start && x + width <= end) {
						[left, top] = [x, y];
						break search;
					}
				}
			}
			placed.push({ left, top, width, height });
			label.style.left = `${left - areaLeft - box.clientLeft}px`;
			label.style.top = `${top - areaTop - box.clientTop}px`;
		}
	}

	for (const { box } of state.layers.get(layer) ?? []) box.remove();
	state.layers.delete(layer);
	const marks = [];
	items.forEach(({ ref, badge, outline }, index) => {
		const node = nodes[index];
		if (!node || !isConnected(node) || node.nodeType !== Node.ELEMENT_NODE) {
			placement.missing.push(ref);
			return;
		}
		if (!badge && !outline) {
			placement.hidden.push(ref);
			return;
		}
		const box = document.createElement('div');
		box.style.cssText = 'position: absolute; box-sizing: border-box; pointer-events: none;';
		if (outline) box.style.border = '2px solid #1a73e8';
		let label;
		if (badge) {
			label = document.createElement('span');
			label.style.cssText =
				'position: absolute; padding: 2px 6px; border-radius: 3px;' +
				'background: #ffa500; color: #141414; font: 600 12px system-ui; white-space: pre;';
			label.textContent = badge;
			box.append(label);
		}
		state.root.append(box);
		const mark = { node, box, label };
		marks.push(mark);
		placement[position(mark) ? 'drawn' : 'hidden'].push(ref);
	});
	placeBadges(marks);
	if (marks.length) state.layers.set(layer, marks);
	if (!state.layers.size) {
		state.stop();
	} else {
		state.watchTargets();
		state.sizes.disconnect();
		state.sizes.observe(document.documentElement);
		for (const marks of state.layers.values()) {
			for (const { node } of marks) state.sizes.observe(node);
		}
		state.schedule();
	}
	return placement;
});
