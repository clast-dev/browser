// Installed by WKUserScript in the same isolated world as the ref map.
// eslint-disable-next-line @typescript-eslint/no-unused-expressions
(makePicker, project) => {
	let active;
	globalThis.__clastPicker = {
		start(id) {
			if (active) active.controller.cancel();
			const pick = { id, controller: null };
			active = pick;
			pick.controller = makePicker((json) => {
				active = undefined;
				const result = JSON.parse(json);
				const reference =
					result.kind === 'pick' ? project('pick', [id, pick.controller.take()]) : null;
				window.webkit.messageHandlers.clastPick.postMessage(
					JSON.stringify({ id, result, reference })
				);
			});
			return 'ok';
		},
		cancel(id) {
			if (active?.id === id) active.controller.cancel();
			return 'ok';
		}
	};
};
