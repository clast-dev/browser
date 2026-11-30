// Runs in the "clastSignIn" content world, which the page cannot reach.
// Reports a person's sign-in (#102): a submitted password and the username
// typed before it. Only trusted input counts, so a page's own script cannot
// fake one.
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

  addEventListener('input', event => {
    const field = actual(event);
    if (!event.isTrusted || !(field instanceof HTMLInputElement)) return;
    typed.set(field, field.value);
    if (field.type === 'password') secrets.add(field);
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

  // Never a password field, and never the password itself.
  const username = (scope, chosen) => {
    const fields = inputs(scope)
      .filter(field => !secret(field) && filled(field) && field.value !== chosen.value);
    const named = fields.find(field => /\busername\b/.test(field.autocomplete));
    if (named) return named.value;
    const before = fields.filter(field =>
      chosen.compareDocumentPosition(field) & Node.DOCUMENT_POSITION_PRECEDING);
    return before.filter(field => TEXT.has(field.type)).at(-1)?.value ?? '';
  };

  const report = scope => {
    const chosen = scope && password(scope);
    if (!chosen) return;
    // `page` lets the app wait for the page to move on, its sign of success.
    const message = JSON.stringify({
      username: username(scope, chosen),
      password: chosen.value,
      page: location.href,
    });
    const now = Date.now();
    if (message === last.message && now - last.at < ATTEMPT_MS) return;
    last = { message, at: now };
    handler.postMessage(message);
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
})();
