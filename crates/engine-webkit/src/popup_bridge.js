// Installed by WKUserScript twice in every frame, before the page's scripts,
// as `console_bridge.js` is: in the page's world, where it wraps
// `window.open`, and in a world of its own, which hears of each call through
// events named `channel` and tells the app whether it returned a window.
// eslint-disable-next-line @typescript-eslint/no-unused-expressions
(inPage, channel) => {
	'use strict';
	if (inPage) {
		const { CustomEvent, Proxy, window } = globalThis;
		const { apply } = Reflect;
		const { dispatchEvent } = EventTarget.prototype;
		window.open = new Proxy(window.open, {
			__proto__: null,
			apply(target, self, args) {
				const opened = apply(target, self, args);
				try {
					const detail = opened === null;
					apply(dispatchEvent, window, [new CustomEvent(channel, { __proto__: null, detail })]);
				} catch {
					// The page still gets its window.
				}
				return opened;
			}
		});
		return;
	}

	// A page that calls `open` in a loop must not flood the app.
	const BURST = 20;
	const WINDOW = 100;
	const handler = window.webkit.messageHandlers.clastPopup;
	let sent = 0;
	addEventListener(
		channel,
		(event) => {
			if (!sent) setTimeout(() => (sent = 0), WINDOW);
			if (++sent <= BURST) handler.postMessage(event.detail ? 'none' : 'window');
		},
		true
	);
};
