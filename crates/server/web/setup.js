// The first visit: a few questions, all of them already answered.
import { bringBack } from '/backup.js';
import { api, h, button, words, field, size, count, newKey, moreShares } from '/lib.js';

export function setup(root, finished) {
  let code = '', found, answers = {}, made;
  const at = location.host;
  const page = (n, title, body, next, back) => {
    const error = h('p.bad', { role: 'alert', hidden: true });
    const go = h('button.button.main', { type: 'submit' }, next.text ?? 'Continue');
    const f = h('form.panel', {
      onsubmit: async e => {
        e.preventDefault();
        go.disabled = true;
        error.hidden = true;
        try {
          await next.run(Object.fromEntries(new FormData(f)));
        } catch (e) {
          error.textContent = words(e);
          error.hidden = false;
        }
        go.disabled = false;
      },
    }, h('img.logo', { src: '/icon.svg', alt: '' }), h('div.steps', { role: 'img', 'aria-label': `Step ${n} of 7` }, Array.from({ length: 7 }, (_, i) => h(`i${i < n ? '.on' : ''}`))),
    h('h1', title), body, error, h('div.actions', back ? button('Back', back) : h('span'), go));
    root.replaceChildren(h('div.center', f));
    f.querySelector('input:not([type=radio])')?.focus();
  };

  const hello = () => page(1, 'Welcome to Trove', [
    h('p', 'Trove keeps your files the same on all your computers. They stay ordinary files on this server. Setting it up takes about a minute, and everything can be changed later.'),
    field('Setup code', h('input.mono', { name: 'code', required: true, autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false', value: code }),
      'It is in the server’s log, so that only you can do this. On Unraid, click the Trove icon and choose Logs. With Docker, run: docker logs trove'),
    h('p.small', 'Did your old server die, and do you have its backup? ', button('Bring a server back', async e => {
      const f = e.target.form, error = f.querySelector('[role=alert]');
      if (!f.reportValidity()) return;
      code = f.elements.code.value;
      try { await bringBack(page, code, hello); } catch (x) { error.textContent = words(x); error.hidden = false; }
    })),
  ], { run: async v => {
    found = await api('POST', 'setup/check', { code: v.code }, { token: '' });
    code = v.code;
    const s = found.suggested;
    answers = { server_name: s.server_name, address: (/^(localhost|127\.|\[::1\])/.test(at) && s.address) || at, library: s.library, name: s.folder.name, directory: '', retention_days: s.retention_days, min_free_bytes: s.min_free_bytes, label: s.label, ...answers };
    checks();
  } });

  const checks = () => {
    const odd = found.checks.filter(c => c.result !== 'ok');
    if (!odd.length) return server();
    const problem = odd.some(c => c.result === 'problem');
    page(1, problem ? 'Something needs fixing first' : 'One thing to know', [
      h('ul.checks', found.checks.map(c => h('li', h(`b.${{ ok: 'good', warning: 'warn', problem: 'bad' }[c.result]}`, { ok: '✓', warning: '!', problem: '✕' }[c.result]), h('div', c.text, c.result !== 'ok' && c.fix && h('div.soft.small', c.fix))))),
    ], problem ? { text: 'Check again', run: async () => { found = await api('POST', 'setup/check', { code }, { token: '' }); checks(); } } : { run: server }, hello);
  };

  const server = () => page(2, 'This server', [
    field('Name', h('input', { name: 'server_name', required: true, value: answers.server_name, maxlength: '100' }), 'Whatever you like to call it.'),
    field('Address', h('input', { name: 'address', required: true, value: answers.address, autocapitalize: 'off', spellcheck: 'false' }), `What other computers will use to reach it, such as nas.local or 192.168.1.20.${answers.address === at ? ' This is the one you used just now.' : ''}`),
  ], { run: v => { Object.assign(answers, v); found.places.filter(p => p.usable).length > 1 || found.places[0]?.note ? place() : first(); } }, hello);

  const place = () => {
    const other = moreShares(found.host);
    page(3, 'Where files live', [
      h('p', 'New folders are made here, as ordinary directories.'),
      found.places.map(p => h('label.choice', h('input', { type: 'radio', name: 'library', value: p.path, checked: p.path === answers.library, disabled: !p.usable, required: true }),
        h('span.grow', h('span.mono', p.path), h('span.hint', `${size(p.free_bytes)} free of ${size(p.total_bytes)}${p.spinning === false ? ', SSD' : p.spinning ? ', hard disk' : ''}`), p.note && h('span.hint', p.note)))),
      other && h('details', h('summary', 'My files are somewhere else'), h('p.small', other)),
    ], { run: v => { Object.assign(answers, v); first(); } }, server);
  };

  const first = () => {
    const name = h('input', { name: 'name', value: answers.name, maxlength: '100', 'aria-label': 'Name of the folder' });
    const back = found.places.filter(p => p.usable).length > 1 || found.places[0]?.note ? place : server;
    page(4, 'Your first folder', [
      h('p', 'A folder is what computers sync. You can add more at any time, for example one for each person and one for everybody.'),
      h('label.choice', h('input', { type: 'radio', name: 'directory', value: '', checked: !answers.directory }), h('span.grow', 'A new folder', name)),
      found.directories.map(d => h('label.choice', h('input', { type: 'radio', name: 'directory', value: d.directory, checked: answers.directory === d.directory }),
        h('span.grow', `Use ${d.name} as it is`, h('span.hint', `${d.items >= 1000 ? '1,000 or more' : d.items} items. Nothing is copied or moved, and other programs can go on using it.`)))),
    ], { run: v => { Object.assign(answers, v); keep(); } }, back);
  };

  const keep = () => page(5, 'Keeping old files', [
    h('p', 'Deleted files and older versions can be brought back for a while.'),
    field('Keep them for (days)', h('input', { type: 'number', name: 'retention_days', min: '1', max: '3650', required: true, value: answers.retention_days })),
    field('Always leave free on the disk (GB)', h('input', { type: 'number', name: 'min_free', min: '0', max: '1000000', step: 'any', required: true, value: +(answers.min_free_bytes / 1e9).toFixed(1) }), 'When less is free, the oldest of them go first.'),
    field('Your name', h('input', { name: 'label', required: true, value: answers.label === 'Me' ? '' : answers.label, placeholder: 'Shown next to what you do', maxlength: '100', autocomplete: 'given-name' })),
  ], { text: 'Set up', run: async v => {
    const before = answers.min_free_bytes, bytes = Math.round(v.min_free * 1e9);
    Object.assign(answers, { retention_days: +v.retention_days, label: v.label, min_free_bytes: Math.abs(bytes - before) < 5e7 ? before : bytes });
    const d = found.directories.find(d => d.directory === answers.directory);
    // Left as suggested, the free space goes on following the size of each disk.
    const same = answers.min_free_bytes === found.suggested.min_free_bytes;
    made = await api('POST', 'setup', {
      code, label: answers.label, server_name: answers.server_name, address: answers.address, library: answers.library, retention_days: answers.retention_days,
      ...(!same && { min_free_bytes: answers.min_free_bytes }), folder: d ? { name: d.name, directory: d.directory } : { name: answers.name.trim() || 'Files' },
    }, { token: '', tries: 1 });
    key();
  } }, first);

  const key = () => page(6, 'Your key', [
    newKey(made, 'This key is you. You sign in with it, now and on other computers. It is shown only this once, so save it somewhere safe, such as a password manager.'),
    h('p.small.soft.spaced', 'Computers that sync do not keep your key. Each gets a pass of its own when you connect it, which is the next step.'),
    h('label.row', h('input', { type: 'checkbox', required: true }), 'I have saved the key'),
  ], { text: 'Continue', run: top });

  // A second key, for running the server. Most people need it only now and then.
  const top = () => page(7, 'The key of the super admin', [
    h('p', 'Every Trove server has a super admin. It has no files. It decides who is an admin, and changes the backup and what protects the server. You are an admin yourself, so day to day you do not need it.'),
    newKey({ label: 'the super admin', secret: made.super_admin_key }, 'Save this key apart from your own, or print it and lock it away. It is shown only this once.'),
    h('p.small.soft.spaced', 'The first time you sign in with it, you add your phone. From then on it takes the key and a code from the phone.'),
    h('label.row', h('input', { type: 'checkbox', required: true }), 'I have saved the key of the super admin'),
  ], { text: 'Continue', run: () => {
    if (!location.hash.startsWith('#/connect')) history.replaceState(null, '', '#/connect');
    return finished(made.secret);
  } });
  hello();
}

// Somebody who lost their key asks for a new one. This browser remembers the request until it is answered.
const asked = {
  get now() { try { return JSON.parse(localStorage.getItem('trove-request')); } catch { return null; } },
  set now(v) { v ? localStorage.setItem('trove-request', JSON.stringify(v)) : localStorage.removeItem('trove-request'); },
};
const alone = f => navigator.locks ? navigator.locks.request('trove-request', f) : f();
function lost(root, finished) {
  const back = () => signIn(root, finished, true);
  const show = (...parts) => root.replaceChildren(h('div.center', h('div.panel', h('img.logo', { src: '/icon.svg', alt: '' }), parts)));
  const ask = () => {
    const error = h('p.bad', { role: 'alert', hidden: true });
    show(h('h1', 'I lost my key'), h('p', 'The person who runs this server can give you a new one. Your files and your connected computers stay as they are.'),
      h('form', {
        onsubmit: async e => {
          e.preventDefault();
          const name = e.target.elements.name.value;
          try {
            asked.now = { ...await api('POST', 'key-requests', { name }, { token: '', tries: 1 }), name };
            wait();
          } catch (x) { error.textContent = words(x); error.hidden = false; }
        },
      }, field('Your name', h('input', { name: 'name', required: true, maxlength: '100', autocomplete: 'name' })), error,
      h('div.actions', button('Back', back), h('button.button.main', { type: 'submit' }, 'Ask for a new key'))),
      h('details.spaced', h('summary', 'I run this server, and nobody can help me'),
        h('p.small', 'On the machine that runs it, enter this. It prints a new key for the super admin and asks for a new phone. No file and no other user changes:'), h('pre', 'docker exec trove /trove-server recover-super-admin'),
        h('p.small.soft', 'Without Docker: trove-server recover-super-admin. Then sign in with it, open Users, and choose “Replace the key” for the one that was lost.')));
    root.querySelector('input').focus();
  };
  const wait = async () => {
    const r = asked.now;
    show(h('h1', 'Read this code to your admin'), h('p', `The person who runs this server sees that ${r.name} asked for a new key. Call them or go to them, and read them this code:`),
      h('div.code', { 'aria-label': r.code.split('').join(' ') }, `${r.code.slice(0, 3)} ${r.code.slice(3)}`),
      h('p', 'Your new key then appears here. You can close this page and come back to it in this browser.'),
      h('p.small.soft', 'Give the code only to somebody you know runs this server. It is how they can tell that it is you.'),
      h('div.actions', button('I found my key', back), button('Forget this request', () => { asked.now = null; back(); })));
    const page = root.firstChild;
    while (page.isConnected) {
      try {
        // Collecting twice would end the first new key, so only one tab at a time may ask, and only once.
        const v = await alone(async () => {
          if (asked.now?.token !== r.token) return null;
          const v = await api('POST', 'key-requests/claim', { token: r.token }, { token: '', tries: 1 });
          if (v.state === 'approved') asked.now = null;
          return v;
        });
        if (!v) {
          if (page.isConnected) show(h('h1', 'This goes on in another tab'), h('p', 'The request was answered or ended in another tab of this browser. If your new key is there, save it there.'), h('div.actions', button('Back to signing in', back)));
          return;
        }
        if (v.state === 'approved') return got(v);
      } catch (e) {
        if (e.code === 'unauthorized') {
          asked.now = null;
          if (page.isConnected) show(h('h1', 'The request has ended'), h('p', 'It was refused, or nobody answered it within a week.'), h('div.actions', button('Back to signing in', back), button('Ask again', ask, 'main')));
          return;
        }
      }
      await new Promise(done => setTimeout(done, 4000));
    }
  };
  const got = v => show(h('h1', 'Your new key'), newKey(v, 'The old one has stopped working. This one is shown only now, so save it somewhere safe, such as a password manager.'),
    h('form', { onsubmit: e => { e.preventDefault(); finished(v.secret); } }, h('label.row.spaced', h('input', { type: 'checkbox', required: true }), 'I have saved the key'), h('div.actions', h('span'), h('button.button.main', { type: 'submit' }, 'Sign in'))));
  asked.now ? wait() : ask();
}

export function signIn(root, finished, stay) {
  if (asked.now && !stay) return lost(root, finished);
  const error = h('p.bad', { role: 'alert', hidden: true }), go = h('button.button.main', { type: 'submit' }, 'Sign in');
  const f = h('form.panel', {
    onsubmit: async e => {
      e.preventDefault();
      go.disabled = true;
      try {
        await finished(f.elements.key.value.trim());
      } catch (x) {
        error.textContent = x.code === 'unauthorized' ? 'That key does not work. Check that all of it is there.' : words(x);
        error.hidden = false;
      }
      go.disabled = false;
    },
  }, h('img.logo', { src: '/icon.svg', alt: '' }), h('h1', location.hash.startsWith('#/connect') ? 'Sign in to connect your computer' : 'Trove'),
  // A name lets password managers keep the key.
  h('input', { name: 'username', autocomplete: 'username', value: 'Trove', hidden: true, readonly: true }),
  field('Your key', h('input.mono', { type: 'password', name: 'key', required: true, autocomplete: 'current-password', placeholder: 'trv_…' }), 'The long code that starts with trv_. It was shown when it was made.'),
  error, h('div.actions', button(asked.now ? 'Back to my request' : 'I lost my key', () => lost(root, finished), 'plain'), go));
  root.replaceChildren(h('div.center', f));
  f.elements.key.focus();
}
