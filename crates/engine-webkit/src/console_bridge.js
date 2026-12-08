// Installed by WKUserScript twice in every frame, before the page's scripts:
// in the page's world, where it wraps `console`, and in a world of its own,
// which hears the wrapper through events named `channel`, a random name the
// page cannot learn, and reports to the app. The page may change any
// built-in later, so what runs after install uses only what it took before.
// eslint-disable-next-line @typescript-eslint/no-unused-expressions
(inPage, channel) => {
	'use strict';
	// One more than the app keeps, so that the app sees the cut and marks it.
	const MAX_TEXT = 8193;
	const { apply, getOwnPropertyDescriptor, getPrototypeOf, has } = Reflect;
	const { hasOwn } = Object;
	const { isArray } = Array;
	const { stringify } = JSON;
	const asString = String;
	const slice = String.prototype.slice;
	const sourceOf = Function.prototype.toString;
	const typeOf = Object.prototype.toString;
	const { toStringTag } = Symbol;
	// WebKit before Safari 18.4 has no `Error.isError`. An error has no tag,
	// and reading another object's could run a getter of the page's.
	const isError =
		Error.isError ??
		((value) => !has(value, toStringTag) && apply(typeOf, value, []) === '[object Error]');
	const cut = (text) => apply(slice, text, [0, MAX_TEXT]);
	const exceptionName = getOwnPropertyDescriptor(DOMException.prototype, 'name').get;
	const exceptionMessage = getOwnPropertyDescriptor(DOMException.prototype, 'message').get;

	// A property's value, without running a getter of the page's. A getter's
	// descriptor has no value of its own, but can inherit one.
	const read = (object, key) => {
		for (let at = object, depth = 0; at && depth < 32; at = getPrototypeOf(at), depth++) {
			const found = getOwnPropertyDescriptor(at, key);
			if (found) return hasOwn(found, 'value') ? found.value : undefined;
		}
	};

	// A DOMException's name and message are getters, which take no other object.
	const domException = (value) => {
		try {
			return [apply(exceptionName, value, []), apply(exceptionMessage, value, [])];
		} catch {
			return undefined;
		}
	};

	const describeObject = (value) => {
		if (isArray(value)) return `Array(${value.length})`;
		const dom = domException(value);
		const stack = read(value, 'stack');
		// An error the parser threw has no stack.
		if (dom || typeof stack === 'string' || isError(value)) {
			const name = dom ? dom[0] : read(value, 'name');
			const message = dom ? dom[1] : read(value, 'message');
			const title = typeof name === 'string' ? name : 'Error';
			const head = typeof message === 'string' && message ? `${title}: ${message}` : title;
			return typeof stack === 'string' && stack ? `${head}\n${stack}` : head;
		}
		const constructor = read(value, 'constructor');
		const type = typeof constructor === 'function' && read(constructor, 'name');
		return typeof type === 'string' && type ? type : 'Object';
	};

	// As Chromium describes a logged value: strings bare, objects by type.
	const describe = (value) => {
		try {
			if (typeof value === 'string') return value;
			if (typeof value === 'bigint') return `${value}n`;
			if (typeof value === 'function') return apply(sourceOf, value, []);
			if (typeof value === 'object' && value) return describeObject(value);
			return asString(value);
		} catch {
			return 'Object';
		}
	};

	if (inPage) {
		const { console, CustomEvent, Error, Proxy, window } = globalThis;
		const { dispatchEvent } = EventTarget.prototype;
		// What V8 logs for a call without arguments; any other logs nothing.
		const unsaid = { __proto__: null, trace: 'console.trace', assert: 'console.assert' };
		const report = (name, level, args, from) => {
			let text = args.length > from ? '' : (unsaid[name] ?? '');
			for (let i = from; i < args.length && text.length < MAX_TEXT; i++) {
				text += (i > from ? ' ' : '') + cut(describe(args[i]));
			}
			// The page can turn stacks off.
			const stack = cut(new Error().stack ?? '');
			const detail = stringify({ __proto__: null, level, text: cut(text), stack });
			apply(dispatchEvent, window, [new CustomEvent(channel, { __proto__: null, detail })]);
		};
		const levels = {
			debug: 'debug',
			trace: 'debug',
			log: 'info',
			info: 'info',
			dir: 'info',
			dirxml: 'info',
			table: 'info',
			group: 'info',
			groupCollapsed: 'info',
			warn: 'warning',
			error: 'error',
			assert: 'error'
		};
		for (const [name, level] of Object.entries(levels)) {
			// A proxy keeps the function's name, length and native look.
			console[name] = new Proxy(console[name], {
				__proto__: null,
				apply(target, self, args) {
					const skipped = name === 'assert' ? 1 : 0;
					if (!skipped || !args[0]) {
						try {
							report(name, level, args, skipped);
						} catch {
							// The page's own call still runs.
						}
					}
					return apply(target, self, args);
				}
			});
		}
		return;
	}

	// Reports go out at once, but a page that floods its console must not
	// flood the app: past `BURST` a `WINDOW` they wait, the newest `KEPT`.
	const BURST = 100;
	const WINDOW = 100;
	const KEPT = 1000;
	const handler = window.webkit.messageHandlers.clastConsole;
	let sent = 0;
	let waiting = [];
	// Errors already sent that the page then handled.
	let caught = [];
	const flush = () => {
		const reports = [...waiting.slice(-KEPT), ...caught.slice(-KEPT)];
		if (reports.length) handler.postMessage(stringify(reports));
		waiting = [];
		caught = [];
	};
	const send = (entry) => {
		if (!sent) {
			setTimeout(() => {
				sent = 0;
				flush();
			}, WINDOW);
		}
		const unsent = entry.caught ? waiting.findIndex(({ id }) => id === entry.caught) : -1;
		if (unsent >= 0) waiting.splice(unsent, 1);
		else (entry.caught ? caught : waiting).push(entry);
		if (++sent <= BURST) flush();
		else if (waiting.length >= 2 * KEPT) waiting = waiting.slice(-KEPT);
	};
	// The page's own handlers can still log after this one: let that go out at
	// once too, as the timer may never run.
	addEventListener(
		'pagehide',
		(event) => {
			if (!event.isTrusted) return;
			sent = 0;
			flush();
		},
		true
	);

	// The script of the innermost frame outside this one. A frame reads
	// `name@url:line:column`.
	const scriptOf = (stack) => {
		for (const frame of cut(stack).split('\n')) {
			const url = /^(?:[^@]*@)?([a-z][a-z0-9+.-]*:.*?)(?::\d+){0,2}$/i.exec(frame)?.[1];
			if (url && !url.startsWith('user-script:')) return cut(url);
		}
	};
	addEventListener(
		channel,
		(event) => {
			const { level, text, stack } = JSON.parse(event.detail);
			send({ level, text, url: scriptOf(stack) });
		},
		true
	);

	// The page's handlers run after these. One that prevents the default has
	// dealt with the error, which then counts as caught.
	const page = crypto.getRandomValues(new Uint32Array(2)).join('-');
	let thrown = 0;
	const uncaught = (event, text, url) => {
		const id = `${page} ${thrown++}`;
		send({ level: 'error', text: cut(text), url, id });
		setTimeout(() => event.defaultPrevented && send({ caught: id }));
	};
	addEventListener(
		'error',
		(event) => {
			// A resource that failed to load is a plain event.
			if (!event.isTrusted || !(event instanceof ErrorEvent)) return;
			const { error, message, filename } = event;
			const text = error && typeof error === 'object' ? describe(error) : message;
			uncaught(event, text, cut(filename));
		},
		true
	);
	addEventListener(
		'unhandledrejection',
		(event) => {
			// WebKit does not mark its own rejection events as trusted.
			const { reason } = event;
			const stack = reason && typeof reason === 'object' && read(reason, 'stack');
			const url = typeof stack === 'string' ? scriptOf(stack) : undefined;
			uncaught(event, `Uncaught (in promise) ${describe(reason)}`, url);
		},
		true
	);
};
