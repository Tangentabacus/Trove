// Small helpers: talking to the server, building the page, and words for numbers and times.

export const session = {
  get token() { return sessionStorage.getItem('trove'); },
  set token(t) { t ? sessionStorage.setItem('trove', t) : sessionStorage.removeItem('trove'); },
};

export class Failure extends Error {
  constructor(status, e) {
    super(e?.message || 'The server gave an answer that makes no sense.');
    Object.assign(this, { status, code: e?.code, hint: e?.hint });
  }
}

const ABC = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
export function ulid(prefix = '') {
  let t = Date.now(), out = '';
  for (let i = 0; i < 10; i++) { out = ABC[t % 32] + out; t = Math.floor(t / 32); }
  for (const b of crypto.getRandomValues(new Uint8Array(16))) out += ABC[b & 31];
  return prefix + out;
}

export const wait = ms => new Promise(r => setTimeout(r, ms));
let ended = () => {}, askCode = async () => false;
export const onSignedOut = f => { ended = f; };
// Asks for a code from the phone, and says whether the server took one.
export const onCodeRequired = f => { askCode = f; };
// Whether somebody is at the page. What it asks for by itself must not keep the super admin signed in.
let touched = Date.now();
for (const e of ['pointerdown', 'pointermove', 'keydown', 'wheel']) addEventListener(e, () => { touched = Date.now(); }, { capture: true, passive: true });

// Calls the API. A change that gets no answer is sent again under the same number, which the server knows.
export async function api(method, path, body, { token = session.token, raw = false, signal, tries = 3, headers: more } = {}) {
  const headers = { ...more };
  if (token) headers.authorization = `Bearer ${token}`;
  if (method !== 'GET' && token) headers['idempotency-key'] = ulid();
  if (Date.now() - touched < 60000) headers['x-trove-used'] = '1';
  if (body !== undefined && !(body instanceof Blob)) {
    headers['content-type'] = 'application/json';
    body = JSON.stringify(body);
  }
  for (let n = 1; ; n++) {
    let r;
    try {
      r = await fetch(path.startsWith('/') ? path : `/api/v1/${path}`, { method, headers, body, signal, cache: 'no-store' });
    } catch (e) {
      if (signal?.aborted) throw e;
      if (n >= tries) throw new Failure(0, { code: 'offline', message: 'The server cannot be reached.', hint: 'Check your connection and that the server is running.' });
      await wait(n * 700);
      continue;
    }
    if (r.ok) return raw ? r : r.json();
    const f = new Failure(r.status, (await r.json().catch(() => null))?.error);
    // It has not been done yet, so with a code it is asked for again, as something new.
    if (f.code === 'code_required' && token && token === session.token && path !== 'self/code/confirm') {
      if (!await askCode()) throw new Failure(403, { code: 'no_code', message: 'Nothing was changed, because there was no code.' });
      headers['idempotency-key'] = ulid();
      n = 0;
      continue;
    }
    if (r.status === 401 && token && token === session.token) { session.token = null; ended(); }
    if (r.status >= 502 && r.status !== 507 && n < tries && !f.code) { await wait(n * 700); continue; }
    throw f;
  }
}

export const enc = encodeURIComponent;
export function query(o) {
  const q = Object.entries(o).filter(([, v]) => v !== undefined && v !== null && v !== '' && v !== false).map(([k, v]) => `${k}=${enc(v)}`);
  return q.length ? `?${q.join('&')}` : '';
}
export async function all(path) {
  const out = [];
  for (let page; ;) {
    const v = await api('GET', path + (page ? `${path.includes('?') ? '&' : '?'}page=${enc(page)}` : ''));
    out.push(...v.items);
    if (!(page = v.next)) return out;
  }
}

// h('p.soft', {onclick}, 'text', child) builds an element. Text is always text and never markup.
export function h(what, ...rest) {
  const [tag, ...classes] = what.split('.');
  const e = document.createElement(tag || 'div');
  if (classes.length) e.className = classes.join(' ');
  if (rest[0]?.constructor === Object) {
    for (const [k, v] of Object.entries(rest.shift())) {
      if (v === undefined || v === null || v === false) continue;
      if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
      else if (k in e && k !== 'list' && k !== 'form' && typeof v !== 'string') e[k] = v;
      else e.setAttribute(k, v === true ? '' : v);
    }
  }
  return add(e, ...rest);
}
// Appends what there is, so that `condition && element` works everywhere.
export function add(e, ...rest) {
  e.append(...rest.flat(9).filter(c => c !== null && c !== undefined && c !== false));
  return e;
}
export function icon(name, cls = '') {
  const ns = 'http://www.w3.org/2000/svg';
  const s = document.createElementNS(ns, 'svg'), u = document.createElementNS(ns, 'use');
  s.setAttribute('class', `icon ${cls}`);
  s.setAttribute('aria-hidden', 'true');
  u.setAttribute('href', `#${name}`);
  s.append(u);
  return s;
}
// The round signs that the Windows app has too: ok, syncing or attention.
export function sign(state) {
  const s = icon(`sign-${state}`);
  s.setAttribute('class', `sign${state === 'syncing' ? ' turn' : ''}`);
  return s;
}
export const button = (text, onclick, cls = '', props = {}) => h(`button.button${cls ? '.' + cls : ''}`, { type: 'button', onclick, ...props }, text);

// Shows a user in their color, the same everywhere. For those who may look at others, the name leads to their page.
let linked = false;
export const linkPeople = on => { linked = on; };
export const person = (p, { link = linked } = {}) =>
  h(`${link && p.key_id ? 'a' : 'span'}.who${p.color ? '.who-' + p.color : ''}`, link && p.key_id ? { href: `#/users/${p.key_id}` } : {}, h('i'), h('span.cut', p.label));

export function toast(text, bad = false) {
  const t = h(`div.toast${bad ? '.bad' : ''}`, text);
  document.getElementById('toasts').append(t);
  setTimeout(() => t.remove(), bad ? 9000 : 4000);
}
export const words = e => e instanceof Failure ? [e.message, e.hint].filter(Boolean).join(' ') : `Something went wrong in this page: ${e.message}`;
// Runs something and tells the user if it fails.
export async function attempt(f, done) {
  try {
    const v = await f();
    if (done) toast(done);
    return v ?? true;
  } catch (e) {
    if (e?.name !== 'AbortError') toast(words(e), true);
    if (!(e instanceof Failure)) console.error(e);
  }
}

// Says that something is on its way, if it takes more than a moment. `where` is the element that it goes in, or a
// function that gives it when the time comes, or gives nothing if there is no need any more.
export async function loading(work, where) {
  const e = h(`div.loading${where ? '' : '.over'}`, { role: 'status' }, h('span.spin'), 'Loading…');
  const slow = setTimeout(() => {
    const at = where instanceof Function ? where() : where ?? document.body;
    if (!at) return;
    at.querySelector(':scope > .loading')?.remove();
    at.append(e);
  }, 400);
  try {
    return await work;
  } finally {
    clearTimeout(slow);
    e.remove();
  }
}

// A dialog. `make(close)` gives its contents; the promise gives what it was closed with.
export function dialog(make, cls = 'box') {
  return new Promise(done => {
    const d = h(`dialog.${cls}`);
    const close = v => { d.close(); d.remove(); done(v); };
    d.addEventListener('cancel', e => { e.preventDefault(); close(); });
    d.addEventListener('click', e => { if (e.target === d && cls === 'view') close(); });
    add(d, make(close));
    document.body.append(d);
    d.showModal();
  });
}
export function confirm(title, text, yes, danger = true) {
  return dialog(close => [
    h('h2', title), ...[text].flat().map(t => h('p', t)),
    h('div.actions', button('Cancel', () => close(false)), button(yes, () => close(true), danger ? 'danger' : 'main')),
  ]);
}
// A form in a dialog. `send(values)` may throw, and then the dialog stays open and shows why.
export function form(title, fields, yes, send) {
  return dialog(close => {
    const error = h('p.bad', { hidden: true, role: 'alert' });
    const go = h('button.button.main', { type: 'submit' }, yes);
    const f = h('form', {
      onsubmit: async e => {
        e.preventDefault();
        go.disabled = true;
        try {
          const v = Object.fromEntries(new FormData(f));
          close((await send(v)) ?? true);
        } catch (e) {
          error.textContent = words(e);
          error.hidden = false;
          go.disabled = false;
        }
      },
    }, h('h2', title), fields, error, h('div.actions', button('Cancel', () => close()), go));
    return f;
  });
}
export const field = (label, input, hint) => h('label.field', h('span', label), input, hint && h('small', hint));

export function menu(at, items) {
  document.querySelector('.menu')?.remove();
  const m = h('div.menu', { role: 'menu' }, items.filter(Boolean).map(([text, f, cls]) =>
    h('button', { role: 'menuitem', type: 'button', class: cls, onclick: () => { away(); f(); } }, text)));
  const away = e => {
    if (e && m.contains(e.target)) return;
    m.remove();
    removeEventListener('pointerdown', away, true);
    removeEventListener('keydown', key, true);
    removeEventListener('scroll', away, true);
  };
  const key = e => {
    const list = [...m.children], i = list.indexOf(document.activeElement);
    if (e.key === 'Escape') { away(); at.focus(); }
    else if (e.key === 'ArrowDown') list[(i + 1) % list.length].focus();
    else if (e.key === 'ArrowUp') list[(i - 1 + list.length) % list.length].focus();
    else return;
    e.preventDefault();
  };
  document.body.append(m);
  const r = at.getBoundingClientRect(), b = m.getBoundingClientRect();
  m.style.left = `${Math.max(8, Math.min(r.right - b.width, innerWidth - b.width - 8))}px`;
  m.style.top = `${r.bottom + b.height + 8 > innerHeight ? Math.max(8, r.top - b.height - 4) : r.bottom + 4}px`;
  m.firstChild?.focus();
  addEventListener('pointerdown', away, true);
  addEventListener('keydown', key, true);
  addEventListener('scroll', away, true);
}

export function size(n) {
  let i = 0;
  while (n >= 999.5 && i < 5) { n /= 1000; i++; }
  return `${i && n < 9.95 ? n.toFixed(1) : Math.round(n)} ${['B', 'KB', 'MB', 'GB', 'TB', 'PB'][i]}`;
}
export const count = (n, one, many = one + 's') => `${n.toLocaleString()} ${n === 1 ? one : many}`;
const day = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium' });
const full = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });
export const date = t => t ? day.format(new Date(t)) : '';
export const moment = t => t ? full.format(new Date(t)) : 'never';
export function ago(t) {
  if (!t) return 'never';
  const s = (Date.now() - new Date(t)) / 1000;
  if (s < 90) return 'just now';
  const f = new Intl.RelativeTimeFormat(undefined, { numeric: 'auto' });
  if (s < 5400) return f.format(-Math.round(s / 60), 'minute');
  if (s < 129600) return f.format(-Math.round(s / 3600), 'hour');
  return s < 2592000 ? f.format(-Math.round(s / 86400), 'day') : date(t);
}

export async function copy(text) {
  try {
    await navigator.clipboard.writeText(text);
    toast('Copied.');
  } catch {
    toast('The browser did not allow copying. Select the text instead.', true);
  }
}
export function save(name, text) {
  const a = h('a', { href: URL.createObjectURL(new Blob([text], { type: 'text/plain' })), download: name });
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 10000);
}

let wasm;
export const rust = () => wasm ??= WebAssembly.instantiateStreaming(fetch('/trove.wasm')).then(m => m.instance.exports);
// A key that was just made: the only time it can be seen.
export function newKey(made, about) {
  const use = !made.pairing_link ? 'Sign in with it in a browser at that address, together with a code from the phone.' : `To connect a computer, open Trove there and enter the address of the server.\nOr choose “I have a link” and paste this: ${made.pairing_link}`;
  const text = `Trove key for ${made.label}\n\nKey: ${made.secret}\nServer: ${location.origin}\n\n${use}\n\nAnyone who has this key can use it. Keep it like a password.\n`;
  return [
    about && h('p', about),
    h('code.secret.mono', made.secret),
    h('div.row', button('Copy', () => copy(made.secret)), button('Download', () => save(`trove-key-${made.label.replace(/[^\w-]+/g, '-')}.txt`, text))),
  ];
}

// How to let Trove reach more of the server's own shares, by the system it runs on.
export const moreShares = host => ({
  unraid: 'In Unraid, click the Trove icon and choose Edit. Pick the share in an empty field called Share. If there is none, press “Add another Path, Port, Variable, Label or Device”, choose Path, set the container path to a name such as /media, and pick the share as the host path. Press Apply, then come back here. The share is then in the list.',
  synology: 'Edit the container in Container Manager and add the shared folder under Volume, with a path such as /media. Then come back here. It is then in the list.',
  docker: 'Add -v /path/on/the/server:/media when starting the container, or the same line under volumes in the compose file. Then come back here. It is then in the list.',
}[host]);
