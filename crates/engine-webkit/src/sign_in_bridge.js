// Runs in the "clastSignIn" content world, which the page cannot reach.
// Reports a person's sign-in (#102): a submitted password and the username
// typed before it. Only trusted input counts, so a page's own script cannot
// fake one. It also reports a shown login form and fills a saved login the
// person picked in the app.
(() => {
  const handler = globalThis.webkit?.messageHandlers?.clastSignIn;
  if (!handler) return;
  // A click, Enter and the submit they cause are one attempt: report it
  // once, but report a later attempt with the same login again.
  const ATTEMPT_MS = 2000;
  let last = { message: '', at: 0 };
  const TEXT = new Set(['text', 'email', 'tel', '']);
  const NAMED_SUBMIT = /log\s*[io]n|sign\s*[io]n|connect|continue|next|submit|anmelden|weiter/i;

  // A page's script can submit a form with a trusted event of its own
  // (`requestSubmit`) and set a field's value, so a password counts only
  // while it still holds what the person's own input left in it.
  const typed = new WeakMap();
  // Password fields stay ones while a Show password control makes them text.
  const secrets = new WeakSet();
  // The element a person acted on, inside a shadow root too: there the
  // window only sees events retargeted to the shadow host.
  const actual = event => event.composedPath()[0];

  // The engine marks the time an agent's text input runs (#149): what it
  // types is the agent's, and a password an agent typed is not offered.
  // A mark the engine could not end, as when the input opened a dialog,
  // runs out on its own.
  let agentUntil = 0;
  const agentTyped = new WeakSet();
  globalThis.clastAgentInput = acting => {
    agentUntil = acting === 'true' ? Date.now() + 10000 : 0;
    return 'ok';
  };

  // Fields whose next input replaces their whole value.
  const replacing = new WeakSet();
  addEventListener('beforeinput', event => {
    const field = actual(event);
    if (!event.isTrusted || !(field instanceof HTMLInputElement)) return;
    // Fields without a text selection (email) report null.
    const whole = field.selectionStart === 0 && field.selectionEnd === field.value.length;
    if (whole) replacing.add(field);
    else replacing.delete(field);
  }, true);

  addEventListener('input', event => {
    const field = actual(event);
    if (!event.isTrusted || !(field instanceof HTMLInputElement)) return;
    typed.set(field, field.value);
    if (field.type === 'password') secrets.add(field);
    // A field stays the agent's while it holds any of the agent's text: a
    // person's edit of one character still leaves the agent's password.
    // Only input that replaced all of it, or emptied it, is the person's.
    if (Date.now() < agentUntil) agentTyped.add(field);
    else if (field.value === '' || replacing.has(field)) agentTyped.delete(field);
  }, true);

  const filled = field => field.value !== '' && !field.disabled;
  const secret = field => field.type === 'password' || secrets.has(field);

  // A form's controls include inputs tied to it by their `form` attribute.
  const inputs = scope => scope instanceof HTMLFormElement
    ? [...scope.elements].filter(field => field instanceof HTMLInputElement)
    : [...scope.querySelectorAll('input')];

  const password = scope => {
    const fields = inputs(scope)
      .filter(field => secret(field) && filled(field) && typed.get(field) === field.value);
    // A sign-up or change form saves the new password, not the current one.
    return fields.find(field => /new-password/.test(field.autocomplete)) ?? fields[0];
  };

  // The username field among `fields` for the password field `chosen`:
  // never a password field.
  const nameField = (fields, chosen) => {
    const others = fields.filter(field => !secret(field) && field !== chosen);
    const named = others.find(field => /\busername\b/.test(field.autocomplete));
    if (named) return named;
    return others.filter(field => TEXT.has(field.type) &&
      chosen.compareDocumentPosition(field) & Node.DOCUMENT_POSITION_PRECEDING).at(-1);
  };

  // Never a password field, and never the password itself.
  const username = (scope, chosen) => nameField(
    inputs(scope).filter(field => filled(field) && field.value !== chosen.value),
    chosen,
  )?.value ?? '';

  // The first step of a two-step sign-in (#149): a username the person
  // typed into a form with no password field. The app keeps it for the
  // password step, whose form has no username.
  // A form that mounts both steps up front keeps its password field hidden
  // on the first. Only a field that names itself the username, or a form
  // whose button moves on to a sign-in, is a first step: a newsletter
  // signup's email is not.
  const STEP = /next|continue|weiter|sign\s*in|log\s*in|anmelden/i;
  // A form's controls include buttons tied to it by their `form` attribute.
  const stepButton = scope => (scope instanceof HTMLFormElement
    ? [...scope.elements]
    : [...scope.querySelectorAll('button, input[type=submit]')])
    .filter(control => control.matches('button, input[type=submit]'))
    .some(button => STEP.test(button.textContent || button.value || ''));
  const firstStep = scope => {
    const fields = inputs(scope);
    if (fields.some(field => secret(field) && visible(field))) return '';
    const field = fields.find(field => !secret(field) && visible(field) && filled(field) &&
      typed.get(field) === field.value && identifier(field));
    if (!field) return '';
    return /\busername\b/.test(field.autocomplete) || stepButton(scope) ? field.value : '';
  };

  const send = message => {
    const now = Date.now();
    if (message === last.message && now - last.at < ATTEMPT_MS) return;
    last = { message, at: now };
    handler.postMessage(message);
  };

  const report = scope => {
    if (!scope) return;
    const chosen = password(scope);
    if (!chosen) {
      const user = firstStep(scope);
      if (user) send(JSON.stringify({ kind: 'identifier', username: user, page: location.href }));
      return;
    }
    // A password prompt that goes away before the next check still gets a
    // form report after it, which the app waits for at the same address.
    watchRoot(chosen.getRootNode());
    present = null;
    later();
    // `page` lets the app wait for the page to move on, its sign of success.
    send(JSON.stringify({
      kind: 'sign-in',
      username: username(scope, chosen),
      password: chosen.value,
      page: location.href,
      agent: agentTyped.has(chosen),
    }));
  };

  const scopeOf = element => element.form ?? element.closest('form') ?? element.getRootNode();

  const submits = element => {
    const button = element.closest('button, input[type=submit], input[type=image], [role=button]');
    if (!button) return false;
    if (button.matches('input')) return true;
    const type = button.getAttribute('type');
    if (button.matches('button') && (type === null || type === 'submit')) return true;
    return NAMED_SUBMIT.test(button.textContent ?? '');
  };

  addEventListener('submit', event => {
    if (event.isTrusted) report(event.target);
  }, true);
  addEventListener('click', event => {
    const target = actual(event);
    if (event.isTrusted && target instanceof Element && submits(target)) {
      report(scopeOf(target));
    }
  }, true);
  addEventListener('keydown', event => {
    const target = actual(event);
    if (event.isTrusted && event.key === 'Enter' && target instanceof HTMLInputElement) {
      report(scopeOf(target));
    }
  }, true);

  // A login form the app can fill with a saved login: a shown password
  // field for the current password, in the document (not a shadow root).
  // macOS 13 WebKit lacks checkVisibility, as in page_dom.js.
  const visible = field => {
    if (field.getClientRects().length === 0) return false;
    if (field.checkVisibility) {
      return field.checkVisibility({ opacityProperty: true, visibilityProperty: true });
    }
    const style = getComputedStyle(field);
    return style.visibility === 'visible' && style.opacity !== '0';
  };
  // A field seen as a password field stays one when a Show password control
  // makes it text (#157).
  const fillable = () => {
    for (const field of document.querySelectorAll('input[type=password]')) secrets.add(field);
    return [...document.querySelectorAll('input')].find(field =>
      secret(field) && !field.disabled && !field.readOnly &&
      !/new-password/.test(field.autocomplete) && visible(field));
  };

  // Tell the app whether a login form shows when the document loads, then
  // when one shows or goes away, as when a single-page app swaps its sign-in
  // view in and out, and again when the page's address changes while it
  // shows: the app offers it on that page. The first report also withdraws
  // an offer the previous document at the same address left.
  // `password` also counts a disabled or read-only password field, as while
  // a page submits: a sign-in that keeps its address has finished only once
  // no password field shows (#149).
  let shown = null;
  let present = null;
  // Shadow roots a sign-in happened in.
  const roots = new Set();
  let page = '';
  const look = () => {
    const now = Boolean(fillable());
    const field = [document, ...roots].some(root => [...root.querySelectorAll('input')]
      .some(input => secret(input) && visible(input)));
    if (now !== shown || field !== present || (now && location.href !== page)) {
      handler.postMessage(JSON.stringify({
        kind: 'form', page: location.href, shown: now, password: field,
      }));
    }
    shown = now;
    present = field;
    page = location.href;
  };
  // At most one check per 250 ms: a page that changes its DOM all the time
  // must not postpone it forever.
  let pending = 0;
  const later = () => {
    pending ||= setTimeout(() => {
      pending = 0;
      look();
    }, 250);
  };
  addEventListener('DOMContentLoaded', look);
  addEventListener('popstate', later);
  addEventListener('hashchange', later);
  // A page restored from the back/forward cache reports again: the page
  // shown meanwhile withdrew its offer.
  addEventListener('pageshow', event => {
    if (!event.isTrusted || !event.persisted) return;
    shown = null;
    look();
  }, true);
  const watched = {
    subtree: true,
    childList: true,
    attributes: true,
    attributeFilter: ['type', 'hidden', 'style', 'class', 'disabled', 'readonly', 'autocomplete'],
  };
  const observer = new MutationObserver(later);
  observer.observe(document, watched);
  // A sign-in in a shadow root: its password field counts too, so its
  // removal there reports (#149).
  const watchRoot = root => {
    if (!(root instanceof ShadowRoot) || roots.has(root)) return;
    roots.add(root);
    observer.observe(root, watched);
  };

  // Fill a saved login into the form, which the person chose in the app.
  // The value counts as their own input, so submitting it offers nothing
  // new to save. Only this world can call it.
  const put = (field, value) => {
    field.value = value;
    typed.set(field, value);
    if (field.type === 'password') secrets.add(field);
    for (const type of ['input', 'change']) {
      field.dispatchEvent(new Event(type, { bubbles: true, composed: true }));
    }
  };
  // A username or email field of a saved-login fill, as page_dom.js tests it.
  const identifier = field => {
    if (!(field instanceof HTMLInputElement) || field.disabled) return false;
    if (/\b(username|email)\b/.test(field.autocomplete)) {
      return field.type !== 'password' && field.type !== 'hidden';
    }
    if (field.type === 'email') return true;
    if (field.type !== 'text' && field.type !== 'tel') return false;
    const form = field.form ?? field.closest('form');
    if (form?.querySelector('input[type=password]')) return true;
    return /user|login|email|account|identifier/i.test(`${field.name} ${field.id} ${field.autocomplete}`);
  };
  // The kind of field a saved-login fill can bind, or none.
  const kindOf = field => {
    if (field instanceof HTMLInputElement && field.type === 'password') return 'password';
    return identifier(field) ? 'username' : '';
  };
  // A field an agent asked to fill, kept by the field itself under a binding
  // id, so a replaced or moved field is not the bound one.
  const bound = new Map();
  const unbind = id => {
    const held = bound.get(id);
    bound.delete(id);
    return { field: held?.field.deref(), kind: held?.kind };
  };
  const sameSite = origin => {
    const opaque = globalThis.origin === 'null' && location.protocol !== 'file:';
    return !opaque && `${location.protocol}//${location.host}` === origin;
  };
  // The page's DOM nodes reach this world only through events, so binding
  // takes two steps. This one listens, once and briefly, for an event whose
  // name holds a nonce the page never sees, and the nonce names the binding.
  globalThis.clastArmBind = () => {
    const id = [...crypto.getRandomValues(new Uint8Array(16))]
      .map(byte => byte.toString(16).padStart(2, '0')).join('');
    const type = `clast-bind-${id}`;
    const listener = event => {
      removeEventListener(type, listener, true);
      const field = event.target;
      const kind = kindOf(field);
      if (kind && field.getRootNode() === document) {
        bound.set(id, { field: new WeakRef(field), kind });
        // Few at a time, as the app keeps: the oldest goes first.
        while (bound.size > 8) bound.delete(bound.keys().next().value);
      }
    };
    addEventListener(type, listener, true);
    setTimeout(() => removeEventListener(type, listener, true), 5000);
    return id;
  };
  // The origin of this document and the kind of the field ('password' or
  // 'username') if it holds the field bound under `id`, as JSON.
  globalThis.clastBound = id => {
    const held = bound.get(id);
    const here = `${location.protocol}//${location.host}`;
    if (!held?.field.deref()?.isConnected || !sameSite(here)) {
      bound.delete(id);
      return '';
    }
    return JSON.stringify({ origin: here, field: held.kind });
  };
  // Fill the bound field, once. A password field gets the password, and the
  // username goes to the form's username field as in the person's fill; a
  // username field gets the username only. A page that replaces the field
  // meanwhile gets nothing.
  globalThis.clastFillBound = (id, origin, user, secretValue) => {
    const { field, kind } = unbind(id);
    const usable = () => field?.isConnected && kindOf(field) === kind &&
      !field.disabled && !field.readOnly && sameSite(origin);
    if (!usable()) return 'stale';
    if (kind === 'username') {
      put(field, user);
      return 'filled';
    }
    const name = nameField(inputs(scopeOf(field)), field);
    if (name) put(name, user);
    if (!usable()) return 'stale';
    put(field, secretValue);
    // An agent's fill: the password is the agent's, never offered to save.
    agentTyped.add(field);
    return 'filled';
  };
  globalThis.clastFillLogin = (origin, user, secretValue) => {
    // The page may have moved to another site since the app offered it.
    // A sandboxed document has the address of its site but an opaque origin.
    const opaque = globalThis.origin === 'null' && location.protocol !== 'file:';
    if (opaque || `${location.protocol}//${location.host}` !== origin) return 'other-site';
    const field = fillable();
    if (!field) return 'no-form';
    const name = nameField(inputs(scopeOf(field)), field);
    if (name) put(name, user);
    // The page may render its password field anew on the username's input.
    const now = fillable();
    if (!now) return 'no-form';
    put(now, secretValue);
    return 'filled';
  };
})();
