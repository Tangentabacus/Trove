// Codes from an authenticator app: signing in with one, giving one when the server asks, and turning them on or off.
import { api, h, button, dialog, confirm, attempt, field, words, copy, save, count, session, toast } from '/lib.js';

const LOST = 'docker exec trove /trove-server recover-super-admin';
const entry = props => h('input.mono.digits', { name: 'code', required: true, inputmode: 'numeric', autocomplete: 'one-time-code', autocapitalize: 'off', spellcheck: 'false', maxlength: '20', placeholder: '123 456', ...props });
const help = () => h('details.small', h('summary', 'I do not have my phone'),
  h('p', 'Enter one of your recovery codes instead. Each works once.'),
  h('p', 'Without those, ask somebody who runs this server to turn your codes off. You can then sign in with your key alone and set them up on a new phone.'),
  h('p', 'For the super admin, enter this on the machine that runs Trove. It prints a new key and asks for a new phone, and nothing else changes:'), h('pre', LOST));

// The browser draws it from the rows of 0 and 1 that the server made.
function qr(rows) {
  const ns = 'http://www.w3.org/2000/svg', s = document.createElementNS(ns, 'svg'), p = document.createElementNS(ns, 'path');
  s.setAttribute('viewBox', `-3 -3 ${rows.length + 6} ${rows.length + 6}`);
  s.setAttribute('class', 'qr');
  s.setAttribute('role', 'img');
  s.setAttribute('aria-label', 'QR code for the authenticator app');
  p.setAttribute('d', rows.flatMap((r, y) => [...r].map((c, x) => c === '1' ? `M${x} ${y}h1v1h-1z` : '')).join(''));
  s.append(p);
  return s;
}
const scan = v => [
  h('ol', h('li', 'Open an authenticator app on your phone, such as Google Authenticator, Microsoft Authenticator or 1Password.'), h('li', 'Add an account there and scan this:')),
  qr(v.qr),
  h('details.small', h('summary', 'I cannot scan it'), h('p', 'Enter this key in the app:'), h('code.secret.mono', v.secret.replace(/(.{4})(?=.)/g, '$1 ')), h('p', h('a', { href: v.uri }, 'Or open the app on this phone'))),
];
const recovery = codes => [
  h('p', 'If you lose the phone, each of these gets you in once. Keep them where the phone is not, for example on paper.'),
  h('pre.secret.mono', codes.join('\n')),
  h('div.row', button('Copy', () => copy(codes.join('\n'))), button('Download', () => save('trove-recovery-codes.txt', `Recovery codes for Trove at ${location.origin}\n\n${codes.join('\n')}\n\nEach works once in place of a code from your phone.\n`))),
];

// This browser is not asked again once it has given a code. The end of the key says whose it was.
const KNOWN = 'trove-known';
const all = () => { try { return JSON.parse(localStorage.getItem(KNOWN)) ?? {}; } catch { return {}; } };
const end = () => sessionStorage.getItem('trove-end');
export function known(key) {
  sessionStorage.setItem('trove-end', key.slice(-4));
  return all()[end()];
}
export const remember = token => { if (end() && token) localStorage.setItem(KNOWN, JSON.stringify({ ...all(), [end()]: token })); };

// The second step of signing in. `send(code)` tries it. Gives nothing if the person went back.
export async function second(root, fresh, key, send) {
  const v = fresh && await api('POST', 'self/code', {}, { token: key });
  return new Promise(done => {
    const error = h('p.bad', { role: 'alert', hidden: true }), go = h('button.button.main', { type: 'submit' }, 'Sign in');
    const page = (title, ...body) => root.replaceChildren(h('div.center', h('div.panel', h('img.logo', { src: '/icon.svg', alt: '' }), h('h1', title), body)));
    const f = h('form', { onsubmit: async e => {
      e.preventDefault();
      go.disabled = true;
      try {
        const d = await send(f.elements.code.value);
        if (!d.recovery_codes) return done(d);
        page('Keep these recovery codes', recovery(d.recovery_codes), h('form', { onsubmit: e => { e.preventDefault(); done(d); } },
          h('label.row.spaced', h('input', { type: 'checkbox', required: true }), 'I have saved the codes'), h('div.actions', h('span'), h('button.button.main', { type: 'submit' }, 'Continue'))));
      } catch (x) {
        error.textContent = words(x);
        error.hidden = false;
        go.disabled = false;
        f.elements.code.select();
      }
    } }, field(fresh ? 'The six digits that the app shows now' : 'Code from your authenticator app', entry()), error, !fresh && help(),
    h('div.actions', button('Back', () => done()), go));
    page(fresh ? 'Add your phone' : 'One more step', fresh && h('p', 'The super admin signs in with the key and a code from a phone. That way, the key alone is worth nothing to anybody who finds it.'), fresh && scan(v), f);
    f.elements.code.focus();
  });
}

// Several requests that need a code at once ask only one question.
let asking;
export const askCode = () => asking ??= dialog(close => {
  const error = h('p.bad', { hidden: true, role: 'alert' }), go = h('button.button.main', { type: 'submit' }, 'Confirm');
  const f = h('form', { onsubmit: async e => {
    e.preventDefault();
    go.disabled = true;
    try {
      await api('POST', 'self/code/confirm', { code: f.elements.code.value });
      close(true);
    } catch (x) {
      error.textContent = words(x);
      error.hidden = false;
      go.disabled = false;
      f.elements.code.select();
    }
  } }, h('h2', 'Confirm that it is you'), field('Code from your authenticator app', entry()), error, help(), h('div.actions', button('Cancel', () => close(false)), go));
  setTimeout(() => f.elements.code.focus());
  return f;
}).finally(() => { asking = undefined; });

// The part of the settings about it.
export function codes(me) {
  const top = me.role === 'super', left = me.recovery_codes_left;
  const again = () => dispatchEvent(new Event('changed'));
  const off = async () => {
    const said = top ? ['You are signed out, and add the new phone when you sign in again. Your recovery codes change too.'] : ['Your key alone is then enough to sign in anywhere.'];
    if (!await confirm(top ? 'Set up a new phone?' : 'Turn off the codes?', said, top ? 'Set up a new phone' : 'Turn off', !top)) return;
    if (!await attempt(() => api('DELETE', `keys/${me.key_id}/code`))) return;
    if (!top) { toast('The codes are off.'); return again(); }
    session.token = null;
    location.reload();
  };
  const on = async () => {
    const v = await attempt(() => api('POST', 'self/code', {}));
    if (!v) return;
    const made = await dialog(close => {
      const error = h('p.bad', { hidden: true, role: 'alert' });
      const f = h('form', { onsubmit: async e => {
        e.preventDefault();
        try { close(await api('POST', 'self/code/confirm', { code: f.elements.code.value })); } catch (x) { error.textContent = words(x); error.hidden = false; }
      } }, h('h2', 'Turn on codes from your phone'), scan(v), field('The six digits that the app shows now', entry()), error,
      h('div.actions', button('Cancel', () => close()), h('button.button.main', { type: 'submit' }, 'Turn on')));
      return f;
    });
    if (!made) return;
    remember(made.known_browser);
    await dialog(close => [h('h2', 'Keep these recovery codes'), recovery(made.recovery_codes), h('div.actions', button('They are saved', () => close(), 'main'))]);
    again();
  };
  return h('div.card', { id: 'codes' }, h('h2', 'Codes from your phone'), !me.code_since
    ? [h('p', 'Your key alone opens your files. With this, a new browser needs a code from an authenticator app on your phone as well, so a key that somebody finds is not enough.'),
      h('p.small.soft', 'You are asked in a new browser, when you connect a computer, and before a few risky steps, such as replacing a key. You are not asked in everyday use, and computers that sync never ask.'),
      button('Turn on', on, 'main')]
    : [h('p', top ? 'The super admin gives a code at every sign-in, and one for each thing that only the super admin can do.' : 'They are on. This browser is remembered, and a new one asks for a code.'),
      h(`p.small${left < 3 ? '.warn' : '.soft'}`, `${count(left, 'recovery code')} left.${left < 3 ? ' Set it up again to get new ones.' : ''}`),
      button(top ? 'Set up a new phone' : 'Turn off', off)]);
}
