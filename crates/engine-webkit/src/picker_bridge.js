// Installed by WKUserScript in the same isolated world as the ref map.
// eslint-disable-next-line @typescript-eslint/no-unused-expressions
(makePicker, project, anchor) => {
	let active;
	globalThis.__clastPicker = {
		start(id) {
			if (active) active.controller.cancel();
			const pick = { id, controller: null };
			active = pick;
			pick.controller = makePicker((json) => {
				active = undefined;
				const result = JSON.parse(json);
				const node = result.kind === 'pick' ? pick.controller.take() : null;
				const reference = node ? project('pick', [id, node]) : null;
				const described = reference ? anchor('describe', node) : null;
				window.webkit.messageHandlers.clastPick.postMessage(
					JSON.stringify({ id, result, reference, anchor: described })
				);
			});
			return 'ok';
		},
		pick(id, x, y, extend) {
			if (active?.id === id) active.controller.pick(x, y, extend);
			return 'ok';
		},
		key(id, name, extend) {
			if (active?.id === id) active.controller.key(name, extend);
			return 'ok';
		},
		cancel(id) {
			if (active?.id === id) active.controller.cancel();
			return 'ok';
		}
	};
};
