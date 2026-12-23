// Runs in the engine's isolated world. The caller resolves the refs here.
// eslint-disable-next-line @typescript-eslint/no-unused-expressions
(function (layer, items, ...nodes) {
	const placement = { drawn: [], hidden: [], missing: [] };
	let state = globalThis.__clastOverlay;
	if (state && !state.host.isConnected) {
		state.stop();
		state = undefined;
	}
	if (items.length && !state) {
		const host = document.createElement('div');
		host.setAttribute('aria-hidden', 'true');
		host.style.cssText =
			'all: initial !important; position: fixed !important; inset: 0 !important;' +
			'z-index: 2147483647 !important; pointer-events: none !important;';
		const root = host.attachShadow({ mode: 'closed' });
		const layers = new Map();
		const events = new AbortController();
		let frame;
		function schedule() {
			if (frame === undefined) frame = requestAnimationFrame(follow);
		}
		function follow() {
			frame = undefined;
			for (const marks of layers.values()) {
				marks.forEach(position);
			}
			if (document.getAnimations().some((animation) => animation.playState === 'running')) {
				schedule();
			}
		}
		const sizes = new ResizeObserver(schedule);
		const changes = new MutationObserver(schedule);
		changes.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
		sizes.observe(document.documentElement);
		for (const type of ['scroll', 'resize', 'transitionrun', 'animationstart']) {
			addEventListener(type, schedule, { capture: true, passive: true, signal: events.signal });
		}
		visualViewport?.addEventListener('resize', schedule, { signal: events.signal });
		visualViewport?.addEventListener('scroll', schedule, { signal: events.signal });
		function stop() {
			events.abort();
			cancelAnimationFrame(frame);
			sizes.disconnect();
			changes.disconnect();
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
		state = globalThis.__clastOverlay = { host, layers, root, sizes, schedule, stop };
	}
	if (!state) return placement;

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
		const parent = (element) =>
			element.assignedSlot ?? element.parentElement ?? element.getRootNode().host;
		// Scroll containers can hide a target whose box is inside the viewport.
		for (let ancestor = parent(node); ancestor && ancestor !== document.documentElement; ancestor = parent(ancestor)) {
			const { overflowX, overflowY, display } = getComputedStyle(ancestor);
			if (display === 'contents' || display === 'inline') continue;
			if (overflowX === 'visible' && overflowY === 'visible') continue;
			const clip = ancestor.getBoundingClientRect();
			if (overflowX !== 'visible') {
				left = Math.max(left, clip.left + ancestor.clientLeft);
				right = Math.min(right, clip.left + ancestor.clientLeft + ancestor.clientWidth);
			}
			if (overflowY !== 'visible') {
				top = Math.max(top, clip.top + ancestor.clientTop);
				bottom = Math.min(bottom, clip.top + ancestor.clientTop + ancestor.clientHeight);
			}
		}
		const visible =
			node.isConnected && right > left && bottom > top &&
			getComputedStyle(node).visibility === 'visible' &&
			(node.checkVisibility?.({ checkOpacity: true }) ?? Number(getComputedStyle(node).opacity) > 0);
		box.hidden = !visible;
		if (visible) {
			box.style.left = `${left}px`;
			box.style.top = `${top}px`;
			box.style.width = `${right - left}px`;
			box.style.height = `${bottom - top}px`;
		}
		return visible;
	}

	for (const { box } of state.layers.get(layer) ?? []) box.remove();
	state.layers.delete(layer);
	const marks = [];
	items.forEach(({ ref, badge, outline }, index) => {
		const node = nodes[index];
		if (!node?.isConnected || node.nodeType !== Node.ELEMENT_NODE) {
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
		if (badge) {
			const label = document.createElement('span');
			label.style.cssText =
				'position: absolute; top: 0; left: 0; padding: 2px 6px; border-radius: 3px;' +
				'background: #ffa500; color: #141414; font: 600 12px system-ui; white-space: pre;';
			label.textContent = badge;
			box.append(label);
		}
		state.root.append(box);
		const mark = { node, box };
		marks.push(mark);
		placement[position(mark) ? 'drawn' : 'hidden'].push(ref);
	});
	if (marks.length) state.layers.set(layer, marks);
	if (!state.layers.size) {
		state.stop();
	} else {
		state.sizes.disconnect();
		state.sizes.observe(document.documentElement);
		for (const marks of state.layers.values()) {
			for (const { node } of marks) state.sizes.observe(node);
		}
		state.schedule();
	}
	return placement;
});
