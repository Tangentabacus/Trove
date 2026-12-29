// The first visit: a few questions, all of them already answered.
import { api, h, button, words, field, size, count, qr, newKey } from '/lib.js';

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
    }, h('img.logo', { src: '/icon.svg', alt: '' }), h('div.steps', { role: 'img', 'aria-label': `Step ${n} of 6` }, Array.from({ length: 6 }, (_, i) => h(`i${i < n ? '.on' : ''}`))),
    h('h1', title), body, error, h('div.actions', back ? button('Back', back) : h('span'), go));
    root.replaceChildren(h('div.center', f));
    f.querySelector('input:not([type=radio])')?.focus();
  };

  const hello = () => page(1, 'Welcome to Trove', [
    h('p', 'Trove keeps your files the same on all your computers. They stay ordinary files on this server. Setting it up takes about a minute, and everything can be changed later.'),
    field('Setup code', h('input.mono', { name: 'code', required: true, autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false', value: code }),
      'It is in the server’s log, so that only you can do this. On Unraid, click the Trove icon and choose Logs. With Docker, run: docker logs trove'),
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
    const other = {
      unraid: 'To use another share, edit the Trove container, add a path with the container path /data/files/ and a name such as Media, and choose the share as the host path. It is then offered here as an existing directory.',
      synology: 'To use another shared folder, edit the container in Container Manager and add it under Volume with the path /data/files/ and a name such as Media. It is then offered here as an existing directory.',
      docker: 'To use another directory, add -v /path/on/the/server:/data/files/Media when starting the container. It is then offered here as an existing directory.',
    }[found.host];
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

  const key = async () => {
    const code = await qr(made.pairing_link).catch(() => null);
    page(6, 'Your key', [
      newKey(made, 'This is how you sign in, here and on your computers. It is shown only now, so save it somewhere safe, such as a password manager.'),
      h('details', { class: 'spaced' }, h('summary', 'Connect a computer with a QR code'), code, h('p.small.soft', 'In Trove on the computer, scan this or paste the pairing link from the downloaded file. You can also do this later.')),
      h('label.row', h('input', { type: 'checkbox', required: true }), 'I have saved the key'),
    ], { text: 'Open Trove', run: () => finished(made.secret) });
  };
  hello();
}

export function signIn(root, finished) {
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
  }, h('img.logo', { src: '/icon.svg', alt: '' }), h('h1', 'Trove'),
  // A name lets password managers keep the key.
  h('input', { name: 'username', autocomplete: 'username', value: 'Trove', hidden: true, readonly: true }),
  field('Your key', h('input.mono', { type: 'password', name: 'key', required: true, autocomplete: 'current-password', placeholder: 'trv_…' }), 'It was shown when it was made. If it is lost, ask the person who runs this server for a new one.'),
  error, h('div.actions', h('span'), go));
  root.replaceChildren(h('div.center', f));
  f.elements.key.focus();
}
