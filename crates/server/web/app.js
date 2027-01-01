// Starts the page: setup, signing in, and moving between views.
import { api, h, icon, sign, button, session, onSignedOut, onCodeRequired, linkPeople, toast, words, all, loading } from '/lib.js';
import { filesView, addFolder } from '/files.js';
import { health, overview, connect, activity, settings } from '/admin.js';
import { users, user, computers } from '/users.js';
import { askCode, second, known as knownBrowser, remember } from '/code.js';
import { backup } from '/backup.js';
import { liveView } from '/live.js';
import { explorer } from '/explore.js';
import { sharedView } from '/share.js';
import { uploading } from '/upload.js';
import { setup, signIn } from '/setup.js';

const root = document.getElementById('app');
let me, folders = [], shares = [], days = 30, requests = 0;
const live = { head: null, reload: () => start(), check: () => check() };

// What this browser is called in the list of devices.
function name() {
  const u = navigator.userAgent;
  const b = /Edg\//.test(u) ? 'Edge' : /Firefox\//.test(u) ? 'Firefox' : /Chrome\//.test(u) ? 'Chrome' : /Safari\//.test(u) ? 'Safari' : 'Browser';
  const s = /iPhone/.test(u) ? 'iPhone' : /iPad/.test(u) ? 'iPad' : /Android/.test(u) ? 'Android' : /Windows/.test(u) ? 'Windows' : /Mac OS/.test(u) ? 'Mac' : /Linux/.test(u) ? 'Linux' : '';
  return s ? `${b} on ${s}` : b;
}
// Trades a key or a one-time code for a token that ends with this tab. Says whether it went through.
async function register(secret) {
  const send = code => loading(api('POST', 'devices', { kind: 'browser', name: name(), known_browser: knownBrowser(secret), ...(code && { code }) }, { token: secret }));
  let d;
  try {
    d = await send();
  } catch (e) {
    if (e.code !== 'code_required' && e.code !== 'code_setup_required') throw e;
    d = await second(root, e.code === 'code_setup_required', secret, send);
    if (!d) return false;
  }
  remember(d.known_browser);
  session.token = d.token;
  return true;
}
onCodeRequired(askCode);

async function start() {
  const code = /^#code=(trh_\w+)$/.exec(location.hash)?.[1];
  if (code) {
    history.replaceState(null, '', '/');
    session.token = null;
    await register(code).catch(e => toast(e.code === 'unauthorized' ? 'That link has been used or is too old.' : words(e), true));
  }
  await loading(begin());
}
async function begin() {
  try {
    if (!session.token) {
      const { status } = await api('GET', 'health', undefined, { token: '' });
      const enter = async key => { await register(key); await start(); };
      return status === 'setup_required' ? setup(root, enter) : signIn(root, enter);
    }
    me = await api('GET', 'self');
    // Until a server has a super admin, its admins may do everything.
    me.top = me.role === 'super' || (me.role === 'admin' && !me.super_admin);
    linkPeople(sees('audit.read'));
    // Someone who runs the server can look into every folder. Their own come first.
    folders = (await all('folders')).map(f => ({ ...f, admin: me.scopes.includes('admin'), me: me.key_id }));
    folders.sort((a, b) => !a.role - !b.role);
    if (sees('audit.read')) days = (await api('GET', 'config').catch(() => null))?.retention_days ?? 30;
    requests = me.scopes.includes('admin') ? (await all('key-requests').catch(() => [])).length : 0;
    folders.forEach(f => { f.retention = days; });
    // Each works like a small folder, with an ID that the server knows.
    shares = (await all('shared')).map(s => ({ ...s, share: true, retention: days }));
  } catch (e) {
    if (!session.token && e.status === 401) return begin();
    root.replaceChildren(h('div.center', h('div.panel', h('h1', 'Trove'), h('p', words(e)), button('Try again', start, 'main'))));
    return;
  }
  frame();
  listen();
}
addEventListener('changed', () => start());
onSignedOut(() => { hints?.abort(); clearTimeout(due); known = null; start(); });

const sees = scope => me.scopes.includes('admin') || me.scopes.includes(scope);
const readable = () => folders.filter(f => f.role || f.admin);
// What can have deleted files in it. A single shared file cannot.
const binned = () => [...readable(), ...shares.filter(s => s.type === 'dir')];
let main;
function frame() {
  main = h('main');
  const side = h('nav.side', { 'aria-label': 'Main' });
  const close = () => { side.classList.remove('open'); document.querySelector('.veil')?.remove(); };
  const open = () => { side.classList.add('open'); side.after(h('div.veil', { onclick: close })); };
  const to = (hash, pic, text, n) => h('a', { href: hash, onclick: close }, icon(pic), h('span.cut', text), n > 0 && h('span.tag.warn', { title: 'Asked for a new key' }, n));
  const brand = () => h('a.brand', { href: '#/' }, h('img', { src: '/icon.svg', alt: '' }), h('span.cut', me.server_name));
  const list = some => some.map(f => to(`#/files/${f.folder_id}`, 'folder', f.name));
  const wide = sees('audit.read'), own = folders.filter(f => f.role), top = me.role === 'super';
  side.append(...[
    brand(), !top && h('h3', wide ? 'My folders' : 'Folders'), ...list(own),
    sees('folders.create') && !top && button([icon('plus'), 'Add folders'], () => addFolder(me, start), 'plain'),
    shares.length > 0 && to('#/shared', 'people', 'Shared with me'),
    binned().length > 0 && !top && to('#/trash', 'trash', 'Deleted files'),
    h('h3', wide ? 'This server' : 'Trove'), wide && to('#/server', 'heart', 'Overview'), wide && to('#/live', 'pulse', 'Live'), wide && to('#/users', 'people', 'Users', requests), me.scopes.includes('admin') && to('#/explore', 'folder', 'All files'), to('#/computers', 'laptop', 'Computers'),
    to('#/activity', 'list', 'Activity'), wide && to('#/backup', 'copies', 'Backup'), to('#/settings', 'gear', 'Settings'),
    top && button([icon('plus'), 'Add folders'], () => addFolder(me, start), 'plain'), top && binned().length > 0 && to('#/trash', 'trash', 'Deleted files'),
  ].filter(Boolean));
  const foot = h('div.health', { role: 'status' }), small = h('span.health');
  side.append(foot);
  root.replaceChildren(h('div.shell', h('header.topbar', button(icon('menu'), open, 'plain', { 'aria-label': 'Menu' }), brand(), h('span.grow'), small), side, main));
  chip = (state, text, more) => {
    foot.replaceChildren(sign(state), h('div.grow', text, more));
    small.replaceChildren(sign(state));
    small.title = text;
  };
  tell();
  show();
}

// The line at the bottom of the menu that says how it goes, with the same signs as the Windows app.
let chip = () => {}, lost = false, known = null, due;
function tell() {
  if (lost) return chip('attention', 'No connection to the server', button('Try again', () => { check(); listen(); }));
  if (uploading()) return chip('syncing', 'Uploading');
  if (!known) return chip('syncing', 'Checking');
  const n = known.notes.length + known.held.length;
  if (n) return chip('attention', n === 1 ? 'Something needs your attention' : `${n} things need your attention`, h('a.small', { href: known.held.length ? `#/files/${known.held[0].folder_id}` : sees('audit.read') ? '#/server' : '#/computers' }, 'Show'));
  if (known.syncing) return chip('syncing', `${known.syncing === 1 ? 'A computer is' : `${known.syncing} computers are`} syncing`);
  chip('ok', 'Everything is up to date');
}
async function check() {
  clearTimeout(due);
  if (!session.token) return;
  try {
    known = await health(me);
    lost = false;
    live.held?.(known.held);
  } catch (e) {
    if (!e.status) lost = true;
  }
  tell();
  clearTimeout(due);
  due = setTimeout(check, lost ? 5000 : document.hidden ? 120000 : 15000);
}
addEventListener('uploads', tell);
document.addEventListener('visibilitychange', () => { if (!document.hidden && session.token && me) check(); });

let turn = 0;
async function show() {
  if (!me || !main?.isConnected) return;
  const [path, search] = location.hash.replace(/^#/, '').split('?');
  const [, view, folder, entry] = path.split('/'), params = new URLSearchParams(search);
  document.querySelectorAll('.side a').forEach(a => {
    const h = a.getAttribute('href');
    const on = h !== '#/' && (path === h.slice(1) || path.startsWith(h.slice(1) + '/'));
    on ? a.setAttribute('aria-current', 'page') : a.removeAttribute('aria-current');
  });
  const mine = ++turn, fresh = h('main');
  main.replaceWith(fresh);
  main = fresh;
  live.head = live.held = null;
  scrollTo(0, 0);
  const usable = readable(), open = [...usable, ...shares];
  // Other people's folders have a page of their own, for those who run the server.
  const theirs = (view === 'files' || view === 'trash') && folders.find(f => f.folder_id === folder && !f.role && f.admin);
  if (theirs) return void location.replace(`#/explore/${folder}${view === 'trash' ? '/trash' : entry ? `/${entry}` : ''}`);
  try {
    if (view === 'files') {
      const f = open.find(f => f.folder_id === folder);
      if (f) await filesView(main, f, entry, { live });
      else main.append(h('p', 'That folder is not there, or you may not see it.'));
    } else if (view === 'trash') {
      const some = binned();
      if (!folder && some.length === 1) return void location.replace(`#/trash/${some[0].folder_id}`);
      if (!folder) main.append(h('h1', 'Deleted files'), h('p', 'Of which folder?'), h('div.list', some.map(f => h('div.item', icon('folder', 'folder'), h('a.name', { href: `#/trash/${f.folder_id}` }, f.name), f.share && h('span.small.soft', `shared by ${f.shared_by}`)))));
      else await filesView(main, open.find(f => f.folder_id === folder), undefined, { trash: true, live });
    } else if (view === 'explore' && me.scopes.includes('admin')) { await explorer(main, me, folders, [folder, entry], params, live);
    } else if (view === 'shared') { sharedView(main, shares);
    } else if (view === 'server') await loading(overview(main, me), main);
    else if (view === 'live') await loading(liveView(main, me), main);
    else if (view === 'backup') await loading(backup(main, me), main);
    else if (view === 'connect') await loading(connect(main, me, folder && decodeURIComponent(folder).slice(0, 60)), main);
    else if (view === 'users' && sees('audit.read')) await loading(folder ? user(main, me, decodeURIComponent(folder), folders) : users(main, me, folders), main);
    else if (view === 'keys' || view === 'computers') await loading(computers(main, me), main);
    else if (view === 'activity') await activity(main, me, folders, params);
    else if (view === 'settings') await loading(settings(main, me), main);
    else if (me.role === 'super') location.replace('#/server');
    else if (usable.length) location.replace(`#/files/${usable[0].folder_id}`);
    else if (shares.length) location.replace('#/shared');
    else main.append(h('div.empty', icon('folder'), h('h1', 'No folder yet'), h('p', sees('folders.create') ? 'Add one to begin.' : 'Ask the person who runs this server to give your key access to a folder.'),
      sees('folders.create') && button('Add folders', () => addFolder(me, start), 'main')));
  } catch (e) {
    if (mine === turn) main.append(h('div.note.bad', h('p', words(e))), button('Try again', show));
    if (!e.code) console.error(e);
  }
}
addEventListener('hashchange', () => /^#code=/.test(location.hash) ? start() : show());

// Hints from the server. EventSource cannot send a header, so the stream is read by hand.
let hints;
async function listen() {
  hints?.abort();
  const mine = hints = new AbortController();
  for (let wait = 1000; !mine.signal.aborted && session.token;) {
    try {
      const r = await api('GET', 'stream', undefined, { raw: true, signal: mine.signal, tries: 1 });
      const reader = r.body.pipeThrough(new TextDecoderStream()).getReader();
      let text = '';
      wait = 1000;
      lost = false;
      check();
      for (; ;) {
        const { value, done } = await reader.read();
        if (done) break;
        text += value;
        const parts = text.split('\n\n');
        text = parts.pop();
        for (const p of parts) {
          const kind = /^event: (.*)$/m.exec(p)?.[1], data = JSON.parse(/^data: (.*)$/m.exec(p)?.[1] ?? '{}');
          if (kind === 'head') live.head?.(data.folder_id);
          if (kind === 'access' || (kind === 'bye' && data.reason === 'revoked')) return start();
        }
      }
    } catch {
      if (mine.signal.aborted) return;
      // One lost stream is not a lost server. Only a second one in a row counts.
      if (wait > 1000) { lost = true; tell(); }
    }
    await new Promise(r => setTimeout(r, wait));
    wait = Math.min(wait * 2, 30000);
  }
}

start();
