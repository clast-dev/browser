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
		const { indexOf, slice, toLowerCase, trimStart } = String.prototype;
		const port = document.createElement('i');
		const tell = (detail) =>
			apply(dispatchEvent, port, [new CustomEvent(channel, { __proto__: null, detail })]);

		// Whether `features` turns `name` on: alone, or with a value that is not
		// 0, no or false.
		const on = (features, name) => {
			const at = apply(indexOf, features, [name]);
			if (at < 0) return false;
			const rest = apply(trimStart, apply(slice, features, [at + name.length]), []);
			if (rest[0] !== '=') return true;
			const value = apply(trimStart, apply(slice, rest, [1]), []);
			return value[0] !== '0' && value[0] !== 'n' && value[0] !== 'f';
		};
		// With `noopener` a call returns no window for a tab that opened, which
		// the app knows of, and for a frame or tab of that name that it reused,
		// which nobody does. Reading an object would run the page's code.
		const unclear = (target, features) => {
			if (target === undefined || features === undefined || features === null) return false;
			if (typeof target !== 'string') return true;
			const name = apply(toLowerCase, target, []);
			if (name === '' || name === '_blank') return false;
			if (typeof features !== 'string') return true;
			const wants = apply(toLowerCase, features, []);
			return on(wants, 'noopener') || on(wants, 'noreferrer');
		};
		const offer = () => {
			const event = new MouseEvent(channel, { cancelable: true, relatedTarget: port });
			if (window.dispatchEvent(event)) return;
			window.open = new Proxy(window.open, {
				__proto__: null,
				apply(target, self, args) {
					// The page still gets its window when telling fails.
					try {
						tell('call');
					} catch {}
					const opened = apply(target, self, args);
					try {
						if (opened === null && !unclear(args[1], args[2])) tell('none');
					} catch {}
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
	// A page that calls `open` in a loop must not flood the app: past `BURST`
	// calls a `WINDOW`, neither a call nor what it returned is told.
	const BURST = 20;
	const WINDOW = 100;
	const handler = window.webkit.messageHandlers.clastPopup;
	let calls = 0;
	const report = ({ detail }) => {
		if (detail === 'call' && !calls++) setTimeout(() => (calls = 0), WINDOW);
		if (calls && calls <= BURST) handler.postMessage(detail);
	};
	const accept = (event) => {
		globalThis.clastPopupPort = event.relatedTarget;
		event.relatedTarget.addEventListener(channel, report);
		event.preventDefault();
	};
	addEventListener(channel, accept, { capture: true, once: true });
	dispatchEvent(new Event(ask));
};
