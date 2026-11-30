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
  // (`requestSubmit`), so only a password the person typed counts.
  const typed = new WeakSet();
  addEventListener('input', event => {
    if (event.isTrusted && event.target instanceof HTMLInputElement) typed.add(event.target);
  }, true);

  const filled = field => field.value !== '' && !field.disabled;

  const password = scope => {
    const fields = [...scope.querySelectorAll('input[type=password]')]
      .filter(field => filled(field) && typed.has(field));
    // A sign-up or change form saves the new password, not the current one.
    return fields.find(field => /new-password/.test(field.autocomplete)) ?? fields[0];
  };

  const username = (scope, secret) => {
    const fields = [...scope.querySelectorAll('input')];
    const named = fields.find(field => /\busername\b/.test(field.autocomplete) && filled(field));
    if (named) return named.value;
    const before = fields.slice(0, fields.indexOf(secret));
    return before.filter(field => TEXT.has(field.type) && filled(field)).at(-1)?.value ?? '';
  };

  const report = scope => {
    const secret = scope && password(scope);
    if (!secret) return;
    const message = JSON.stringify({ username: username(scope, secret), password: secret.value });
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
