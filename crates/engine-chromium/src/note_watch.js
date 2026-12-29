// Runs in the engine's isolated world of a page's document, or of a frame's.
// Tells the engine once per `round` when a noted element left the document or,
// with `awaited`, when anything in it changed. What happens after that is told
// when the next round starts, so nothing between two rounds is lost.
// `awaited` is null in a call that only adds elements to the round. A call for
// a round that is over does nothing.
(function (round, awaited, ...added) {
	// Through the prototypes: a form answers `form.isConnected` with its
	// control of that name.
	const getter = (proto, name) => {
		const { get } = Object.getOwnPropertyDescriptor(proto, name);
		return (node) => get.call(node);
	};
	const isConnected = getter(Node.prototype, 'isConnected');
	const shadowOf = getter(Element.prototype, 'shadowRoot');
	const nameOf = getter(Element.prototype, 'localName');
	const parentOf = getter(Node.prototype, 'parentElement');
	const rootOf = (node) => Node.prototype.getRootNode.call(node);
	const EMPTY_HOST =
		':is(article, aside, blockquote, div, footer, header, main, nav, p, section, span):empty';

	const state = (globalThis.__clastNotes ??= {
		round: undefined,
		// The round before awaited an element. Until this one says whether it
		// does, a change counts.
		awaited: false,
		nodes: new Set(),
		roots: new Set([document]),
		told: false,
		again: false,
		overlays: new WeakSet(),
		observer: new MutationObserver((records) => state.hear(records)),
		hear,
		sizes: new ResizeObserver((entries) => state.resized(entries)),
		// Elements it observes, and those whose first size it has told.
		hosts: new WeakSet(),
		sized: new WeakSet(),
		resized,
		loads: undefined,
		stop() {
			state.observer.disconnect();
			state.sizes.disconnect();
			state.loads?.disconnect();
			delete globalThis.__clastNotes;
		}
	});

	function tell() {
		if (state.told) {
			state.again = true;
		} else {
			state.told = true;
			clastNotes('');
		}
	}

	function observe(root) {
		state.roots.add(root);
		state.observer.observe(root, {
			subtree: true,
			childList: true,
			attributes: state.awaited,
			characterData: state.awaited
		});
	}

	// The shadow trees around `node`: the document's records leave them out.
	function follow(node) {
		for (let root = rootOf(node); root instanceof ShadowRoot; root = rootOf(root.host)) {
			if (!state.roots.has(root)) observe(root);
		}
	}

	// An element can get a shadow tree without a record of it. What shows in
	// the tree mostly gives it, or the one around it, another size, and the
	// script that does it is often one that has just loaded.
	function size(element) {
		if (!element || state.hosts.has(element)) return;
		state.hosts.add(element);
		state.sizes.observe(element);
	}
	function resized(entries) {
		let changed = false;
		for (const { target } of entries) {
			const root = shadowOf(target);
			const attached = root && !state.roots.has(root);
			if (attached) observe(root);
			changed ||= attached || state.sized.has(target);
			state.sized.add(target);
		}
		if (changed && state.awaited) tell();
	}

	// The open shadow trees in `parent`, where an awaited element can come. One
	// that is new can have got it before it was observed.
	function search(parent, proto) {
		for (const element of proto.querySelectorAll.call(parent, '*')) enter(element);
	}
	function enter(element) {
		const root = shadowOf(element);
		if (!root) {
			const own = nameOf(element).includes('-');
			if (own || Element.prototype.matches.call(element, EMPTY_HOST)) size(element);
			if (own) size(parentOf(element));
			return;
		}
		if (!state.roots.has(root)) {
			observe(root);
			if (!first) tell();
		}
		search(root, ShadowRoot.prototype);
	}

	// Whether the page changed. The engine's overlay is in the page too, and
	// each round can put it there or take it out.
	function changes(records) {
		const overlay = globalThis.__clastOverlay?.host;
		if (overlay) state.overlays.add(overlay);
		const inserted = new Set(records.flatMap(({ addedNodes }) => [...addedNodes]));
		return records.some(({ type, target, addedNodes, removedNodes }) => {
			if (type !== 'childList') return !state.overlays.has(target);
			return (
				[...addedNodes].some((node) => isConnected(node) && !state.overlays.has(node)) ||
				[...removedNodes].some((node) => !inserted.has(node) && !state.overlays.has(node))
			);
		});
	}

	function hear(records) {
		if (state.again) return;
		let lost = false;
		for (const node of state.nodes) {
			if (isConnected(node)) {
				follow(node);
			} else {
				state.nodes.delete(node);
				lost = true;
			}
		}
		// The next round finds the shadow trees that came with it.
		if (lost || (state.awaited && changes(records))) tell();
	}

	if (round < state.round) return 'over';
	// An element can have come since the engine looked for it.
	const first = awaited && !state.awaited;
	if (state.round !== round) {
		hear(state.observer.takeRecords());
		const again = state.again;
		state.round = round;
		state.nodes.clear();
		state.told = false;
		state.again = false;
		if (again) tell();
	}
	if (awaited !== null) {
		if (first) tell();
		hear(state.observer.takeRecords());
		state.awaited = awaited;
		state.observer.disconnect();
		// An awaited element can come back in a closed tree it was in.
		const roots = [...state.roots].filter((root) => awaited && isConnected(root));
		state.roots = new Set();
		[document, ...roots].forEach(observe);
		// Those of a call that only added them are followed already.
		state.nodes.forEach(follow);
		if (awaited) {
			size(document.documentElement);
			size(document.body);
			search(document, Document.prototype);
			if (!state.loads) {
				state.loads = new PerformanceObserver(tell);
				state.loads.observe({ type: 'resource' });
			}
		} else {
			state.loads?.disconnect();
			state.loads = undefined;
			state.sizes.disconnect();
			state.hosts = new WeakSet();
			state.sized = new WeakSet();
		}
		const overlay = globalThis.__clastOverlay;
		if (overlay) state.overlays.add(overlay.host);
		added.push(...(overlay?.layers.get('notes') ?? []).map(({ node }) => node));
	} else {
		observe(document);
	}
	for (const node of added) {
		if (isConnected(node)) {
			state.nodes.add(node);
			follow(node);
		} else {
			tell();
		}
	}
	return added.length && isConnected(added[0]) ? 'connected' : 'detached';
});
