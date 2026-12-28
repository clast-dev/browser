// Runs in the engine's isolated world of a page's document, or of a frame's.
// Tells the engine once per `round` when a noted element left the document or,
// with `awaited`, when anything in it changed. What happens after that is told
// when the next round starts, so nothing between two rounds is lost.
// `awaited` is null in a call that only adds elements to the round.
(function (round, awaited, ...added) {
	// Through the prototypes: a form answers `form.isConnected` with its
	// control of that name.
	const getter = (proto, name) => {
		const { get } = Object.getOwnPropertyDescriptor(proto, name);
		return (node) => get.call(node);
	};
	const isConnected = getter(Node.prototype, 'isConnected');
	const shadowOf = getter(Element.prototype, 'shadowRoot');
	const rootOf = (node) => Node.prototype.getRootNode.call(node);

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
		stop() {
			state.observer.disconnect();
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

	// The open shadow trees in `parent`, where an awaited element can come.
	function search(parent, proto) {
		for (const element of proto.querySelectorAll.call(parent, '*')) enter(element);
	}
	function enter(element) {
		const root = shadowOf(element);
		if (!root) return;
		if (!state.roots.has(root)) observe(root);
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
		const changed = state.awaited && changes(records);
		if (changed) {
			for (const { addedNodes } of records) {
				for (const node of addedNodes) {
					if (node.nodeType !== Node.ELEMENT_NODE) continue;
					enter(node);
					search(node, Element.prototype);
				}
			}
		}
		if (lost || changed) tell();
	}

	if (state.round !== round) {
		hear(state.observer.takeRecords());
		const again = state.again;
		state.observer.disconnect();
		state.round = round;
		state.nodes.clear();
		state.roots = new Set([document]);
		state.told = false;
		state.again = false;
		if (again) tell();
	}
	if (awaited !== null) {
		// An element can have come since the engine looked for it.
		if (awaited && !state.awaited) tell();
		state.awaited = awaited;
		// Also those that need no longer be watched for every change.
		state.roots.forEach(observe);
		if (awaited) search(document, Document.prototype);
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
