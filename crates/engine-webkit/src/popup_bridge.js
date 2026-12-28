// Installed by WKUserScript twice in every frame, before the page's scripts,
// as `console_bridge.js` is: in a world of its own, and in the page's, where
// it wraps `window.open`. The first hears of each call and tells the app
// whether the page was refused a window.
//
// They meet through a node that no document holds, so the page cannot reach
// it and it keeps its listener when the page rewrites its document. The page's
// side offers the node in an event named `channel`, a random name the page
// cannot learn. WebKit starts the two in any order, so the other side asks for
// the offer too. After a rewrite both run again and the first node stays.
// eslint-disable-next-line @typescript-eslint/no-unused-expressions
(inPage, channel) => {
	'use strict';
	const ask = `${channel} ask`;
	if (inPage) {
		const { CustomEvent, Proxy, window } = globalThis;
		const { apply } = Reflect;
		const { dispatchEvent } = EventTarget.prototype;
		const { includes, toLowerCase } = String.prototype;
		const port = document.createElement('i');

		// With `noopener` a call returns no window for a tab that opened, which
		// the app knows of, and for a frame or tab of that name that it reused,
		// which nobody does. Reading an object would run the page's code.
		const unclear = (target, features) => {
			if (target === undefined || features === undefined) return false;
			if (typeof target !== 'string' || typeof features !== 'string') return true;
			const name = apply(toLowerCase, target, []);
			const wants = apply(toLowerCase, features, []);
			const quiet =
				apply(includes, wants, ['noopener']) || apply(includes, wants, ['noreferrer']);
			return quiet && name !== '' && name !== '_blank';
		};
		const offer = () => {
			const event = new MouseEvent(channel, { cancelable: true, relatedTarget: port });
			if (window.dispatchEvent(event)) return;
			window.open = new Proxy(window.open, {
				__proto__: null,
				apply(target, self, args) {
					const opened = apply(target, self, args);
					try {
						const detail = opened === null && !unclear(args[1], args[2]);
						apply(dispatchEvent, port, [new CustomEvent(channel, { __proto__: null, detail })]);
					} catch {
						// The page still gets its window.
					}
					return opened;
				}
			});
		};
		window.addEventListener(ask, offer, { once: true });
		offer();
		return;
	}

	// Kept in this world, which the document's rewrite leaves alone.
	if (globalThis.clastPopupPort) return;
	// A page that calls `open` in a loop must not flood the app.
	const BURST = 20;
	const WINDOW = 100;
	const handler = window.webkit.messageHandlers.clastPopup;
	let sent = 0;
	const report = (event) => {
		if (!sent) setTimeout(() => (sent = 0), WINDOW);
		if (++sent <= BURST) handler.postMessage(event.detail ? 'none' : 'window');
	};
	const accept = (event) => {
		globalThis.clastPopupPort = event.relatedTarget;
		event.relatedTarget.addEventListener(channel, report);
		event.preventDefault();
	};
	addEventListener(channel, accept, { capture: true, once: true });
	dispatchEvent(new Event(ask));
};
