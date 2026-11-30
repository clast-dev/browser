// Runs in the "clastSignIn" content world, which the page cannot reach.
// Reports a person's sign-in (#102): a submitted password and the username
// typed before it. Only trusted input counts, so a page's own script cannot
// fake one.
(() => {
  const handler = globalThis.webkit?.messageHandlers?.clastSignIn;
  if (!handler) return;
  let last = '';
  const TEXT = new Set(['text', 'email', 'tel', '']);
  const NAMED_SUBMIT = /log\s*in|sign\s*in|continue|next|submit|anmelden|weiter/i;

  // A page's script can submit a form with a trusted event of its own
  // (`requestSubmit`) and set a field's value, so a password counts only
  // while it still holds what the person's own input left in it.
  const typed = new WeakMap();
  // Password fields stay ones while a Show password control makes them text.
  const secrets = new WeakSet();
  addEventListener('input', event => {
    const field = event.target;
    if (!event.isTrusted || !(field instanceof HTMLInputElement)) return;
    typed.set(field, field.value);
    if (field.type === 'password') secrets.add(field);
  }, true);

  const filled = field => field.value !== '' && !field.disabled;
  const secret = field => field.type === 'password' || secrets.has(field);

  const password = scope => {
    const fields = [...scope.querySelectorAll('input')]
      .filter(field => secret(field) && filled(field) && typed.get(field) === field.value);
    // A sign-up or change form saves the new password, not the current one.
    return fields.find(field => /new-password/.test(field.autocomplete)) ?? fields[0];
  };

  const username = (scope, chosen) => {
    const fields = [...scope.querySelectorAll('input')].filter(field => !secret(field));
    const named = fields.find(field => /\busername\b/.test(field.autocomplete) && filled(field));
    if (named) return named.value;
    const before = fields.filter(field =>
      chosen.compareDocumentPosition(field) & Node.DOCUMENT_POSITION_PRECEDING);
    return before.filter(field => TEXT.has(field.type) && filled(field)).at(-1)?.value ?? '';
  };

  const report = scope => {
    const chosen = scope && password(scope);
    if (!chosen) return;
    const message = JSON.stringify({ username: username(scope, chosen), password: chosen.value });
    if (message === last) return;
    last = message;
    handler.postMessage(message);
  };

  const scopeOf = element => element.form ?? element.closest('form') ?? document;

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
    if (event.isTrusted && event.target instanceof Element && submits(event.target)) {
      report(scopeOf(event.target));
    }
  }, true);
  addEventListener('keydown', event => {
    const target = event.target;
    if (event.isTrusted && event.key === 'Enter' && target instanceof HTMLInputElement) {
      report(scopeOf(target));
    }
  }, true);
})();
