// Everything about the server itself: health, computers, people, activity and settings.
import { brief } from '/backup.js';
import { api, all, enc, Failure, h, add, icon, sign, button, toast, attempt, dialog, confirm, form, field, menu, query, size, count, moment, ago, newKey, copy, session, save, loading } from '/lib.js';
import { holds, question } from '/rewind.js';

const title = (main, text, ...more) => { document.title = `${text} – Trove`; add(main, h('div.head', h('h1.grow', text), ...more)); };
const card = (label, value, more, cls) => h('div.card', h('div.small.soft', label), h(`div.big${cls ? '.' + cls : ''}`, value), more && h('div.small.soft', more));

// What is wrong, in words, and how many computers are syncing now. `status` is there for people who may see it.
export async function health(me) {
  const wide = me.scopes.includes('admin') || me.scopes.includes('audit.read');
  const [s, devices, held] = await Promise.all([wide ? api('GET', 'status') : null, all('devices'), holds()]);
  // Those are asked as questions, with buttons.
  if (held.length && s) s.problems = s.problems.filter(p => p.kind !== 'change_held');
  const notes = s ? problems(s) : [];
  let syncing = 0;
  const conflicts = new Map(), online = d => Date.now() - new Date(d.last_seen_at) < 120000;
  const computers = devices.filter(d => d.kind === 'sync' && !d.revoked_at).sort((a, b) => new Date(b.last_seen_at) - new Date(a.last_seen_at));
  for (const d of computers) {
    const here = online(d);
    if (here && d.folders.some(f => f.state === 'syncing' && f.pending?.count)) syncing++;
    for (const f of d.folders) {
      const issues = (f.issues ?? []).filter(i => i.issue !== 'conflict'), n = issues.length;
      // All computers have the same conflicts. One that is away may not know that they were settled.
      const c = conflicts.get(f.name);
      if (!c) conflicts.set(f.name, new Map(two(f)));
      else if (here) for (const [path, i] of two(f)) c.set(path, i);
      if (f.state === 'stopped') s || notes.push(['warn', [`${d.name} has stopped syncing ${f.name}. ${f.reason || ''} Open Trove on that computer to settle it.`]]);
      else if (n) notes.push(['warn', [`${count(n, 'item')} in ${f.name} cannot sync on ${d.name}. Open Trove on that computer to settle ${n === 1 ? 'it' : 'them'}. `, h('details', h('summary.small', 'Show'), issues.map(i => h('p.small', h('span.mono', i.path ?? ''), ' ', i.detail ?? i.issue)))]]);
    }
  }
  for (const [name, c] of conflicts) {
    if (c.size) notes.push(['warn', [`${count(c.size, 'item')} in ${name} ${c.size === 1 ? 'has' : 'have'} two versions, because of changes in two places. Open Trove on a computer that syncs it to choose. `, h('details', h('summary.small', 'Show'), [...c.keys()].map(path => h('p.small', h('span.mono', path))))]]);
  }
  return { status: s, notes, syncing, held };
}
const two = f => (f.issues ?? []).filter(i => i.issue === 'conflict').map(i => [i.path, i]);

const problems = s => s.problems.map(p => [p.serious ? 'bad' : 'warn', [p.text, p.detail && h('div.small.soft', p.detail)]]);

export async function overview(main, me) {
  title(main, me.server_name);
  const { status: s, notes, held } = await health(me);
  for (const f of s.indexing_folders) notes.push(['', `Trove is still reading ${f}.`]);
  if (s.backup.restoring && !s.backup.restoring.error) notes.push(['', [brief(s.backup), ' ', h('a', { href: '#/backup' }, 'Show')]]);
  if (me.scopes.includes('admin')) {
    const [requests, keys, alerts] = await Promise.all([all('key-requests'), all('keys'), api('GET', 'alerts')]);
    if (requests.length) notes.push(['warn', [`${requests.map(r => r.name).join(', ')} asked for a new key. `, h('a', { href: '#/keys' }, 'Answer')]]);
    if (onlyOne(keys)) notes.push(['warn', ['Only one key can run this server. If it is lost, nobody can help from here. ', h('a', { href: '#/keys' }, 'Make an emergency key')]]);
    if (!s.backup.target && !s.backup.restoring) notes.push(['', ['If this server or its disk dies, your files here are gone. ', h('a', { href: '#/backup' }, 'Set up a backup')]]);
    if (!alerts.email && !alerts.push) notes.push(['', ['Trove can write to you when something goes wrong. ', h('a', { href: '#/settings' }, 'Set up alerts')]]);
  }
  const asked = q => { const e = question(q, () => e.remove()); return e; };
  add(main, held.map(asked), notes.length || held.length ? h('div', notes.map(([c, t]) => h(`div.note.said${c ? '.' + c : ''}`, c && sign('attention'), h('div.grow', t)))) : h('div.note.row', sign('ok'), h('p', 'Everything is up to date.')));
  add(main, h('div.cards',
    card('Files', s.counts.files.toLocaleString(), size(s.files_bytes)), card('Computers', s.counts.devices, `${count(s.counts.keys, 'key')}`),
    card('Older versions', size(s.old_versions_bytes), 'removed by themselves in time'),
    card('Refused or failed today', s.last_24_hours.denied + s.last_24_hours.failed, h('a', { href: '#/activity?result=denied&result=failed' }, 'Show them'))));
  add(main, h('div.card', h('h2', 'Disks'), s.disks.map(d => h('div', { class: 'disk' }, h('div.row.between', d.share ? h('span', `Share “${d.share}”`) : h('span.mono', d.path), h('span.soft.small', `${size(d.free_bytes)} free of ${size(d.total_bytes)}`)),
    h('progress', { max: d.total_bytes, value: d.total_bytes - d.free_bytes, 'aria-label': `Use of ${d.share ?? d.path}` }), h('p.small.soft', d.holds.join(', ')))),
    s.disks.some(d => d.share) && h('p.small.soft', 'For a share, Unraid counts only the disks and pools that the share is on so far.'),
    s.array_bytes && h('p.small.soft', `All data disks of the Unraid array together: ${size(s.array_bytes)}. Pools are not included.`)));
  add(main, h('div.card', h('h2', 'Backup'), h('p', brief(s.backup)), h('p', h('a', { href: '#/backup' }, 'Show'))));
  add(main, h('p.small.soft', `Trove ${s.version}, started ${ago(Date.now() - s.uptime_seconds * 1000)}. All files were last checked for damage: ${ago(s.last_scrub_at)}.`));
}

const APP = 'https://github.com/Tangentabacus/Trove/releases/latest';
const getApp = text => h('a', { href: APP, target: '_blank', rel: 'noreferrer' }, text);
const here = location.port ? location.host : `${location.host}:443`;
// `name` is there when the app sent the user here.
export async function connect(main, me, name) {
  title(main, name ? `Connect ${name}` : 'Connect a computer');
  const names = me.access.map(a => a.name).join(', ');
  add(main, h('p.soft', `It is connected as ${me.label}${names ? ` and can sync: ${names}` : ''}. The computer gets a pass of its own, so your key is not stored on it.`));
  const known = new Set((await all('devices')).map(d => d.device_id)), done = h('div', { role: 'status' });
  let waiting = false;
  const wait = async () => {
    if (waiting) return;
    waiting = true;
    for (let n = 0; n < 200 && main.isConnected; n++) {
      const d = (await all('devices').catch(() => [])).find(d => d.kind === 'sync' && d.key_id === me.key_id && !d.revoked_at && !known.has(d.device_id));
      if (d) {
        known.add(d.device_id);
        done.replaceChildren(h('div.note', h('p', h('b', `${d.name} is connected.`), ' Choose its folders in the Trove window there. You can close this page.'), h('p', h('a', { href: '#/keys' }, 'See all computers'))));
        break;
      }
      await new Promise(r => setTimeout(r, 3000));
    }
    waiting = false;
  };
  const link = () => attempt(() => api('POST', 'handoff', { kind: 'sync' }));
  add(main, done);
  // Only Windows has an app so far.
  if (name || /Windows/.test(navigator.userAgent)) {
    const hint = h('p.small.soft', 'If the browser asks, allow it to open Trove.');
    add(main, h('div.card', h('h2', name ?? 'This computer'), h('p', 'This opens the Trove app on the computer you are using now and connects it. There is nothing to copy.'),
      h('p', button([icon('laptop'), 'Connect this computer'], async () => {
        const v = await link();
        if (!v) return;
        // The address that this page came from is known to work from here.
        location.href = /^(localhost|127\.|\[::1\])/.test(location.host) ? v.link : v.link.replace(/^trove:\/\/[^/]+/, `trove://${here}`);
        hint.replaceChildren('Nothing happened? ', getApp('Install Trove for Windows'), ', and then press the button again.');
        wait();
      }, 'main')), hint));
  }
  if (!name && me.scopes.includes('admin')) add(main, h('div.card', h('h2', 'Many computers'),
    h('p', 'For a team or a shared computer. Trove installs without questions, with Microsoft Intune for example, and everyone who uses the computer has the folders you choose. Nobody has to sign in to Trove.'),
    button('Set up many computers', () => deploy(me))));
  if (!name) {
    const box = h('div');
    add(main, h('div.card', h('h2', 'Another computer'),
      h('ol', h('li', 'On that computer, ', getApp('install Trove for Windows'), ' and open it.'), h('li', 'Enter the address of this server: ', h('b.mono', location.port ? location.host : location.origin)), h('li', 'Sign in with your key in the browser that opens, and press the button there.')),
      h('p', 'Is your key not at hand there? Make a link here and paste it into Trove instead.'), box,
      button('Make a link', async e => {
        const at = e.currentTarget, v = await link();
        if (!v) return;
        box.replaceChildren(h('code.secret.mono.small', v.link), h('div.row', button('Copy the link', () => copy(v.link), 'main'), h('span.small.soft', 'It works once, for 10 minutes. In Trove, choose “I have a link”.')));
        at.remove();
        wait();
      })));
  }
  add(main, h('p', h('a', { href: '#/' }, name ? 'Not now' : 'Back to my files')));
}

// Makes the line for an install command. `key` is there when a key gets a new one.
async function deploy(me, key) {
  const folders = key ? [] : await attempt(() => all('folders'));
  if (!folders) return;
  const made = await form(key ? `A new link for ${key.label}` : 'Set up many computers', [
    key ? h('p', 'The link before stops working. Computers that it has connected stay connected.')
      : [field('What are these computers?', h('input', { name: 'label', required: true, placeholder: 'Front desk computers', autocomplete: 'off', maxlength: '100' })),
        h('fieldset.plain', h('legend', 'Folders on them'), folders.length ? h('table', folders.map(f => h('tr', h('td', f.name), h('td', h('select', { name: `role ${f.folder_id}`, 'aria-label': `Use of ${f.name}` },
          [['', 'Not there'], ['editor', 'Everyone can change files'], ['viewer', 'Everyone can look']].map(([a, b]) => h('option', { value: a }, b))))))) : h('p.small.soft', 'There is no folder yet.'),
        h('p.small.soft', 'You can change this later, and the computers follow.'))],
    field('Where on each computer?', h('input.mono', { name: 'root', required: true, value: 'C:\\Trove', pattern: '[A-Za-z]:[\\\\\\/][^<>:"\\|?*]+' }), 'Each folder is made in here, such as C:\\Trove\\Team. Choose another disk if that has more room.'),
    field('Make files online only', h('select', { name: 'free_after' }, [['', 'When the disk is nearly full'], ['0', 'As soon as they are on the server'], ['1', 'After a day without use'], ['7', 'After a week without use'], ['30', 'After a month without use']].map(([a, b]) => h('option', { value: a }, b))),
      'They stay in the list and download again when somebody opens them. This never touches a file that is not on the server yet.'),
  ], key ? 'Make the link' : 'Next', async v => {
    let k = key;
    if (!k) {
      const access = folders.filter(f => v[`role ${f.folder_id}`]).map(f => ({ folder_id: f.folder_id, role: v[`role ${f.folder_id}`] }));
      if (!access.length) throw new Failure(0, { message: 'Choose at least one folder.' });
      k = await api('POST', 'keys', { label: v.label, access });
    }
    const { link } = await api('POST', `keys/${k.key_id}/deploy-link`, {});
    // The address that this page came from is known to work.
    const at = /^(localhost|127\.|\[::1\])/.test(location.host) ? link : link.replace(/^trove:\/\/[^/]+/, `trove://${here}`);
    const root = v.root.trim().replace(/\\/g, '/').replace(/\/+$/, '');
    return { label: k.label, link: at + (/^c:\/trove$/i.test(root) ? '' : `&root=${enc(root).replace(/%2F/g, '/').replace(/%3A/g, ':')}`) + (v.free_after ? `&free_after=${v.free_after}` : '') };
  });
  if (!made) return;
  const line = `LINK="${made.link}"`;
  await dialog(close => [h('h2', `Install Trove on ${made.label}`),
    h('ol', h('li', 'Download ', h('b', 'Trove-Managed'), ' from the ', getApp('latest release'), '.'),
      h('li', 'In Intune, open Apps, All Apps, Create. Choose Windows and ', h('b', 'Line-of-business app'), ', and select the file.'),
      h('li', 'Paste this under ', h('b', 'Command-line arguments'), ' and set ', h('b', 'Ignore app version'), ' to Yes, because Trove updates itself.', h('code.secret.mono.small', line), button('Copy', () => copy(line), 'main')),
      h('li', 'Assign it as ', h('b', 'Required'), ' to a group of devices. The computers appear here by themselves.')),
    h('details', h('summary', 'Without Intune'), h('p.small', 'Run this as an administrator, or give it to the tool you use:'), h('code.secret.mono.small', `msiexec /i Trove-Managed.msi /qn ${line}`)),
    h('p.small.soft', `The computers look for this server at ${made.link.slice(8).split('/')[0]}.`),
    h('p.warn', 'This is shown only now. Whoever has it can connect a computer and open these folders, and nothing else. When all computers are set up, end the link under “Keys and computers”.'),
    h('div.actions', button('Done', () => close(), 'main'))]);
  if (location.hash === '#/keys') dispatchEvent(new Event('hashchange'));
  else location.hash = '#/keys';
}

const state = (d, f) => f.state === 'stopped' ? ['bad', f.reason || 'Stopped'] : f.state === 'paused' ? ['warn', 'Paused'] : f.issues?.length ? ['warn', two(f).length < f.issues.length ? count(f.issues.length - two(f).length, 'item') + ' cannot sync' : count(f.issues.length, 'item') + ' with two versions']
  : f.behind || f.pending?.count ? ['', `${count((f.behind || 0) + (f.pending?.count || 0), 'change')} to go`] : ['good', 'Up to date'];

const SCOPES = [['admin', 'Run the server', 'Keys, folders, settings, and a look into every folder.'], ['audit.read', 'See everything that happens', 'All events, computers and folders. No file contents.'],
  ['folders.create', 'Create folders', 'For people who sync their own Desktop and Documents.'], ['config.write', 'Change settings', '']];
const scopeBoxes = now => h('fieldset.plain', h('legend', 'May also'), SCOPES.map(([v, t, more]) => h('label.choice', h('input', { type: 'checkbox', name: 'scopes', value: v, checked: now.includes(v) }), h('span', t, more && h('span.hint', more)))));
const ticked = () => [...document.querySelectorAll('dialog[open] input[name=scopes]:checked')].map(i => i.value);

const ROLES = { viewer: 'can look', editor: 'can change files', owner: 'can manage' };

async function handOver(made, about, own) {
  await dialog(close => [h('h2', `The key for ${made.label}`), newKey(made, about), !own && h('p.soft.small.spaced', `A person opens ${location.origin} and signs in with it, and connects their computers from there. A program sends it along with its requests.`),
    h('p.warn', 'The key is shown only now.'), h('div.actions', button('It is saved', () => close(), 'main'))]);
}

const why = open => h('details.card', { open }, h('summary', h('b', 'How keys and computers work')), h('div.cards.spaced',
  h('div', h('h2', icon('key'), ' A key is a person'), h('p', 'You sign in with it, and it decides which folders you may open. Keep it in a password manager. Programs that work with Trove have one too. Whoever runs this server can look into every folder.')),
  h('div', h('h2', icon('laptop'), ' A computer has its own pass'), h('p', 'It gets one when you connect it, and keeps it by itself. You never see it or type it. It opens the same folders as your key. Where the computer has a security chip, the pass works only together with that chip, so nobody can use a copy of it.'))),
h('p', h('b', 'Why both? '), 'If a laptop is lost, you cut off that laptop and whatever was connected from it. Your key and your other computers go on as before. Whoever has the laptop never gets your key, and cannot run this server with it. And you can replace your key without connecting every computer again.'));

const onlyOne = keys => keys.filter(k => !k.revoked_at && k.scopes.includes('admin')).length === 1;

export async function people(main, me, folders) {
  const admin = me.scopes.includes('admin'), everyone = admin || me.scopes.includes('audit.read');
  title(main, 'Keys and computers', admin && button([icon('plus'), 'New key'], () => make()), h('a.button.main', { href: '#/connect' }, icon('plus'), 'Connect a computer'));
  add(main, h('p.soft', 'Each person has one key. Under it are the computers that person has connected.'));
  const urgent = h('div'), about = h('div'), box = h('div');
  add(main, urgent, about, box);
  const make = async () => {
    const v = await form('New key', [
      field('Who or what is it for?', h('input', { name: 'label', required: true, placeholder: 'Vera', autocomplete: 'off' })),
      folders.length > 0 && h('fieldset.plain', h('legend', 'Folders'), h('table', folders.map(f => h('tr', h('td', f.name), h('td', h('select', { name: `role ${f.folder_id}`, 'aria-label': `Role on ${f.name}` },
        [['', 'No access'], ['viewer', 'Can look'], ['editor', 'Can change files'], ['owner', 'Can manage']].map(([a, b]) => h('option', { value: a }, b)))))))),
      scopeBoxes([]),
    ], 'Create', v => api('POST', 'keys', { label: v.label, scopes: ticked(), access: folders.filter(f => v[`role ${f.folder_id}`]).map(f => ({ folder_id: f.folder_id, role: v[`role ${f.folder_id}`] })) }));
    if (v?.secret) { await handOver(v, `This is for ${v.label} only. It is like a password.`); load(); }
  };
  const load = async () => {
    const [keys, devices, requests] = await Promise.all([everyone ? all('keys') : [me], all('devices'), admin ? all('key-requests') : []]);
    const active = keys.filter(k => !k.revoked_at);
    const now = me.device.device_id, live = devices.filter(d => !d.revoked_at), computers = live.filter(d => d.kind === 'sync');
    urgent.replaceChildren(...requests.map(r => h('div.note.warn', h('p', h('b', `${r.name} asked for a new key`), h('span.small.soft', ` ${ago(r.created_at)}${r.ip ? `, from ${r.ip}` : ''}`)),
      h('div.row', button('Give a new key', () => approve(r, active), 'main'), button('Dismiss', async () => { if (await attempt(() => api('DELETE', `key-requests/${r.request_id}`), 'Dismissed.')) load(); })))),
    ...(admin && onlyOne(keys) ? [h('div.note', h('p', h('b', 'Make an emergency key')), h('p', 'Only one key can run this server. An emergency key is a second one that you print and lock away. With it you can always get back in and replace anybody’s lost key, yours included.'), button('Make an emergency key', emergency))] : []));
    if (!about.firstChild) about.append(why(computers.length < 2));
    const row = d => h('div.device', h('div.row.between', h('div.row', icon(d.kind === 'sync' ? 'laptop' : 'list'), h('b', d.name), d.device_id === now && h('span.tag.good', 'This page'), d.shared && h('span.tag', 'Shared computer'), d.chip_since && h('span.tag', { title: 'It proves with its security chip that it is this computer. A copy of its disk cannot sign in.' }, 'Verified by its chip')),
      (d.key_id === me.key_id || admin) && button(icon('more'), e => menu(e.currentTarget, [
        ['Rename', () => form('Rename', field('Name', h('input', { name: 'name', value: d.name, required: true })), 'Rename', v => api('PATCH', `devices/${d.device_id}`, v)).then(ok => ok && load())],
        admin && d.chip_since && ['Reset its security chip', async () => {
          if (await confirm(`Reset the security chip of ${d.name}?`, ['Do this if the computer was repaired or its chip was cleared, and Trove asks for the key there. It goes on by itself within a few minutes, without the key.', 'If the computer may have been stolen or its disk copied, cut it off instead. After a reset, the first one that comes with its sign-in is taken for the right one.'], 'Reset')
            && await attempt(() => api('DELETE', `devices/${d.device_id}/chip`), `The chip of ${d.name} is reset.`)) load();
        }],
        ['Cut off', async () => {
          if (await confirm(`Cut off ${d.name}?`, ['It stops syncing at once, and so does everything that was connected through it.', 'Files that are already on it stay there, because the server cannot reach into it.'], 'Cut off')
            && await attempt(() => api('DELETE', `devices/${d.device_id}`), `${d.name} is cut off.`)) load();
        }, 'bad']]), 'plain', { 'aria-label': `Actions for ${d.name}` })),
    h('div.small.soft', [d.platform, `seen ${ago(d.last_seen_at)}`, d.last_ip].filter(Boolean).join(' · ')),
    d.folders.length > 0 && h('table', d.folders.map(f => { const [c, t] = state(d, f); return h('tr', h('td', f.name), h('td', h(`span.tag${c ? '.' + c : ''}`, t), f.issues?.length > 0 && h('details', h('summary.small', 'Show'), f.issues.map(i => h('p.small', h('span.mono', i.path ?? ''), ' ', i.detail ?? i.issue)))), h('td.small.soft', f.synced_at ? `in step ${ago(f.synced_at)}` : '')); })));
    // The folders of a person, each a way into it for those who may look.
    const opens = k => {
      const all = k.scopes.includes('admin') ? ['Can look into every folder'] : [];
      const own = k.access.map(a => [admin ? h('a', { href: `#/files/${a.folder_id}` }, a.name) : a.name, ` (${ROLES[a.role]})`]);
      return [...all, ...own].flatMap((x, i) => i ? [', ', x] : [x]).concat(all.length || own.length ? [] : ['No folders']);
    };
    const card = k => {
      const mine = k.key_id === me.key_id, own = computers.filter(d => d.key_id === k.key_id), pages = live.filter(d => d.kind === 'browser' && d.key_id === k.key_id);
      return h('div.card', h('div.row.between', h('div.row', icon('key'), h('b', k.label), mine && h('span.tag.good', 'You'), k.deploy_link_since && h('span.tag', 'Link for many computers'), k.scopes.map(s => h('span.tag', SCOPES.find(x => x[0] === s)?.[1] ?? s))),
        admin && button(icon('more'), e => menu(e.currentTarget, [
          ['Change', () => form(`Change ${k.label}`, [field('Name', h('input', { name: 'label', value: k.label, required: true })), scopeBoxes(k.scopes)], 'Save', v => api('PATCH', `keys/${k.key_id}`, { label: v.label, scopes: ticked() })).then(ok => ok && load())],
          ['Replace the key', () => roll(k)],
          !k.scopes.length && k.access.length > 0 && ['Link for many computers', () => deploy(me, k)],
          k.deploy_link_since && ['End the link', async () => {
            if (await confirm(`End the link for ${k.label}?`, ['No other computer can connect with it. Those that are connected go on as before.', 'If Intune still uses it, new computers there will not get Trove until you give it a new link.'], 'End the link')
              && await attempt(() => api('DELETE', `keys/${k.key_id}/deploy-link`), 'The link has ended.')) load();
          }],
          ['Revoke', async () => {
            if (await confirm(`Revoke the key of ${k.label}?`, [`${k.device_count ? `${count(k.device_count, 'device')} stop${k.device_count === 1 ? 's' : ''} at once. ` : ''}This cannot be undone.`, 'Files that are already on those computers stay there.'], 'Revoke')
              && await attempt(() => api('DELETE', `keys/${k.key_id}`), 'The key is revoked.')) load();
          }, 'bad']]), 'plain', { 'aria-label': `Actions for ${k.label}` })),
      h('div.small.soft', opens(k), k.last_used_at && ` · used ${ago(k.last_used_at)}`),
      h('div.devices', own.length ? own.map(row) : h('p.device.small.soft', mine ? ['No computer yet. ', h('a', { href: '#/connect' }, 'Connect one')] : 'No computer yet.'),
        pages.length > 0 && h('details.device', h('summary.small', count(pages.length, 'open browser page')), pages.map(row))));
    };
    box.replaceChildren(...active.sort((a, b) => (b.key_id === me.key_id) - (a.key_id === me.key_id)).map(card));
  };
  // The name proves nothing. The code does, because the admin gets it from the person and not from the request.
  const approve = async (r, keys) => {
    const like = keys.find(k => k.label.toLowerCase() === r.name.trim().toLowerCase());
    const ok = await form(`A new key for ${r.name}`, [
      h('p', 'Anybody can type a name, so make sure that it is really them. Call them on a number you already had, or meet them, and ask for the code on their screen.'),
      field('Which key did they lose?', h('select', { name: 'key_id', required: true }, h('option', { value: '' }, 'Choose'), keys.map(k => h('option', { value: k.key_id, selected: k === like }, k.scopes.includes('admin') ? `${k.label} (runs the server)` : k.label)))),
      field('Code on their screen', h('input.mono', { name: 'code', required: true, inputmode: 'numeric', autocomplete: 'off', placeholder: '123 456', maxlength: '9' })),
      h('p.small.soft', 'The new key appears on their screen, not here. The old one stops working then. Their computers stay connected.'),
    ], 'Give a new key', v => api('POST', `key-requests/${r.request_id}/approve`, v));
    if (ok) { toast('Approved. The new key is on their screen.'); load(); }
  };
  const emergency = async () => {
    const v = await attempt(() => api('POST', 'keys', { label: 'Emergency', scopes: ['admin'] }));
    if (v?.secret) { await handOver(v, 'Print it, or store it apart from your own key. Whoever has it can run this server and open every file, so keep it locked away and do not use it day to day.', true); load(); }
  };
  const roll = async k => {
    const v = await form(`Replace the key of ${k.label}`, [h('p', 'The old key stops working, and there is a new one. Use this if the key may have been seen by someone else.'),
      h('label.choice', h('input', { type: 'radio', name: 'how', value: '', checked: true }), h('span', 'Computers stay connected', h('span.hint', 'Only the key itself changes.'))),
      h('label.choice', h('input', { type: 'radio', name: 'how', value: 'all' }), h('span', 'Cut off all its computers as well', h('span.hint', 'If the key was stolen. Each has to be connected again.')))], 'Replace',
    v => api('POST', `keys/${k.key_id}/roll`, { revoke_devices: v.how === 'all' }));
    if (v?.secret) { await handOver(v, 'This is the new key.'); load(); }
  };
  await load();
}

const ALL = ['file', 'folder', 'device', 'key', 'auth', 'sync', 'server', 'config'].map(t => `type=${t}.*`).join('&');
const GROUPS = [[ALL, 'What happened'], ['type=file.*', 'Files'], ['type=device.*', 'Computers'], ['type=key.*', 'Keys'], ['type=auth.*', 'Sign-ins'], ['type=folder.*', 'Folders'],
  ['type=sync.*', 'Syncing'], ['type=server.*', 'The server'], ['type=config.*', 'Settings'], ['', 'Every single request']];
export async function activity(main, me, folders, params) {
  title(main, 'Activity', button('Export', e => menu(e.currentTarget, [['As a spreadsheet (CSV)', () => get('csv')], ['As JSON lines', () => get('ndjson')]])));
  const f = h('form.row.card', { onsubmit: e => { e.preventDefault(); load(); }, onchange: () => load() },
    h('div.search.grow', icon('search'), h('input', { type: 'search', name: 'q', placeholder: 'A file name or a word', 'aria-label': 'Search', value: params.get('q') ?? '' })),
    h('select', { name: 'type', 'aria-label': 'Kind', class: 'auto' }, GROUPS.map(([v, t]) => h('option', { value: v, selected: params.has('result') && v === '' }, t))),
    folders.length > 1 && h('select', { name: 'folder_id', 'aria-label': 'Folder', class: 'auto' }, h('option', { value: '' }, 'All folders'), folders.map(x => h('option', { value: x.folder_id }, x.name))),
    h('select', { name: 'result', 'aria-label': 'Result', class: 'auto' }, h('option', { value: '' }, 'Any result'), h('option', { value: 'result=denied&result=failed', selected: params.has('result') }, 'Refused or failed')));
  const list = h('div.list'), more = h('p');
  add(main, f, list, more);
  const path = extra => {
    const { type, result, ...v } = Object.fromEntries(new FormData(f));
    const q = [query({ ...v, ...extra }).slice(1), type, result].filter(Boolean).join('&');
    return q ? `?${q}` : '';
  };
  const get = async format => {
    const r = await attempt(() => api('GET', `events/export${path({ format })}`, undefined, { raw: true }));
    if (r) save(`trove-events.${format}`, await r.text());
  };
  let turn = 0;
  const load = async before => {
    const mine = ++turn;
    const v = await attempt(() => loading(api('GET', `events${path({ limit: 100, before })}`), () => {
      if (mine !== turn) return;
      if (before) return more;
      list.replaceChildren();
      return list;
    }));
    if (!v || mine !== turn) return;
    if (!before) list.replaceChildren();
    list.append(...v.items.map(e => h('div.event', h('time.small.soft', { title: e.at }, moment(e.at)), h('details', h('summary', h('span', { class: e.result === 'failed' || e.result === 'denied' ? 'bad' : '' }, e.message)), h('pre', JSON.stringify(e, null, 1))),
      e.result !== 'ok' && h(`span.tag.${e.result === 'superseded' ? 'warn' : 'bad'}`, { denied: 'refused', failed: 'failed', superseded: 'overtaken' }[e.result]))));
    if (!list.children.length && !v.next_before) list.append(h('p.empty', 'Nothing matches.'));
    more.replaceChildren(...(v.next_before ? [button('Show older', () => load(v.next_before))] : []));
  };
  await load();
}

export async function settings(main, me) {
  title(main, 'Settings');
  const admin = me.scopes.includes('admin'), may = admin || me.scopes.includes('config.write');
  const [c, told] = await Promise.all([(may || me.scopes.includes('audit.read')) && api('GET', 'config').catch(() => null), admin && alerts()]);
  add(main, c && serverSettings(c, may), told, admin && away());
  add(main, h('div.card', h('h2', 'You'), h('p', `You are signed in as ${me.label}.`),
    h('p.soft.small', 'Closing this tab signs you out here. Your computers stay connected.'), button([icon('out'), 'Sign out'], async () => {
      // Without keep_added, the computers connected from this page would be cut off too.
      await api('DELETE', `devices/${me.device.device_id}?keep_added=true`).catch(() => {});
      session.token = null;
      location.reload();
    })));
}

// Reaching the server from anywhere, through a Tailscale of its own.
function away() {
  const box = h('div', { role: 'status' }), card = h('div.card', { id: 'away' }, h('h2', 'Away from home'), box);
  const link = (href, text, cls = '') => h(`a${cls}`, { href, target: '_blank', rel: 'noreferrer' }, text);
  let last = '', renewing = false;
  const change = async want => { const v = await attempt(() => api('PATCH', 'away', want)); if (v) draw(v); return v; };
  const off = async () => {
    if (await confirm('Turn off access away from home?', ['Computers reach this server only on its own network then. They go on syncing when they are back.', 'The server signs out of Tailscale. To turn it on again, you sign in again.'], 'Turn off')) await change({ on: false });
  };
  const draw = v => {
    if (JSON.stringify(v) === last) return;
    last = JSON.stringify(v);
    const signIn = v.sign_in_url && /^https?:/.test(v.sign_in_url) && link(v.sign_in_url, 'Sign in to Tailscale', '.button.main');
    const stop = button('Turn off', off);
    if (!v.on) {
      box.replaceChildren(...[h('p', 'Your computers can keep syncing when they are on another network, such as in a café or at work. Trove uses Tailscale for this, a service that connects your own devices privately. It is free for personal use, and nothing on your router has to change.'),
        h('p.small.soft', 'Your files stay encrypted between your computer and this server. Tailscale cannot read them, and this opens nothing to the rest of the internet.'),
        v.why_not ? h('p.warn', v.why_not) : h('p', button('Turn on', () => change({ on: true }), 'main'))]);
    } else if (v.state === 'sign_in') {
      box.replaceChildren(h('p', h('b', 'One step left: '), 'sign in to Tailscale and confirm that this server may join. If you have no account yet, you can make one there with Google, Microsoft, Apple or GitHub.'),
        h('div.row', signIn, stop), h('p.small.soft', 'Use your own account. Whoever signs in here takes the server into their network. This page goes on by itself.'));
    } else if (v.state === 'approve') {
      box.replaceChildren(h('p', 'The server is signed in and waits until you approve it in ', link('https://login.tailscale.com/admin/machines', 'your list of machines at Tailscale'), '.'), h('div.row', stop));
    } else if (v.state === 'on') {
      box.replaceChildren(...[h('div.row', sign('ok'), h('span', 'This server can be reached from anywhere', v.account && `, by devices of ${v.account}`, '.')),
        h('p', 'In Trove on each computer, choose ', h('b', 'Set up'), ' when it offers this, or look in its settings. Computers and phones that already use Tailscale can open ', h('a.mono', { href: `https://${v.address}` }, `https://${v.address}`), ' in a browser.'),
        v.expires_at && h('p.small.soft', `Tailscale asks you to sign in again on ${moment(v.expires_at)}. To avoid that, open `, link('https://login.tailscale.com/admin/machines', 'your machines at Tailscale'), `, find ${v.name?.split('.')[0] ?? 'this server'} and choose “Disable key expiry” in its menu.`),
        h('div.row', signIn || (v.expires_at && button('Sign in again now', async () => { renewing = true; await change({ sign_in: true }); })), stop)].filter(Boolean));
    } else {
      box.replaceChildren(...[h('p', v.state === 'unavailable' ? v.why_not ?? 'It could not be started.' : 'Connecting to Tailscale…'), v.state === 'starting' && v.trouble && h('p.small.soft', v.trouble), h('div.row', stop)].filter(Boolean));
    }
  };
  (async () => {
    // Follows along while somebody signs in on another page.
    for (let first = true; first || card.isConnected; first = false) {
      const ask = api('GET', 'away').catch(() => null), v = await (first ? loading(ask, box) : ask);
      if (v && card.isConnected) draw(v);
      await new Promise(r => setTimeout(r, !v || (v.on && (v.state !== 'on' || renewing)) ? 1500 : 10000));
    }
  })();
  return card;
}

function serverSettings(c, may) {
  const GB = 1e9;
  const n = (name, value, min, max, props = {}) => h('input', { type: 'number', name, value: value ?? '', min: String(min), max: String(max), disabled: !may, ...props });
  const f = h('form.card', {
    onsubmit: async e => {
      e.preventDefault();
      const v = Object.fromEntries(new FormData(f)), list = s => s.split(/[\s,]+/).filter(Boolean);
      const want = {
        server_name: v.server_name, address: v.address, retention_days: +v.retention_days, silent_after_days: +v.silent_after_days, scrub_interval_days: +v.scrub_interval_days,
        min_free_bytes: v.min_free === '' ? null : Math.round(+v.min_free * GB), event_retention_days: v.event_retention_days === '' ? null : +v.event_retention_days,
        tls_names: list(v.tls_names), trusted_proxies: list(v.trusted_proxies), mdns: f.elements.mdns.checked, ...(c.chip_check && { chip_check: v.chip_check }),
      };
      const changed = Object.fromEntries(Object.entries(want).filter(([k, x]) => JSON.stringify(x) !== JSON.stringify(c[k]) && !(k === 'min_free_bytes' && c[k] && x && Math.abs(x - c[k]) < GB / 20)));
      if (!Object.keys(changed).length) return toast('Nothing has changed.');
      if (changed.retention_days < c.retention_days && !await confirm('Keep old files for a shorter time?', `Older versions and deleted files of more than ${count(changed.retention_days, 'day')} ago are destroyed within a minute. This cannot be undone.`, 'Shorten')) return;
      if (changed.event_retention_days && !await confirm('Delete old activity?', `Everything in the log older than ${count(changed.event_retention_days, 'day')} is deleted, and so on every day from now on.`, 'Delete old activity')) return;
      if (changed.chip_check === 'required' && !await confirm('Refuse computers without a security chip?', 'Computers that are connected and have none, or whose Trove is older than 0.7.0, stop syncing until you change this back. Under “Keys and computers” you see which ones are verified by their chip.', 'Refuse them')) return;
      const now = await attempt(() => api('PATCH', 'config', changed), 'Saved.');
      if (now) c = now;
    },
  },
  h('h2', 'This server'),
  field('Name', h('input', { name: 'server_name', value: c.server_name, required: true, disabled: !may })),
  field('Address', h('input', { name: 'address', value: c.address, placeholder: location.host, disabled: !may }), 'What other computers use to reach it, such as nas.local or 192.168.1.20. Pairing links carry it.'),
  field('Keep deleted files and older versions for (days)', n('retention_days', c.retention_days, 1, 3650, { required: true })),
  field('Leave free on each disk (GB)', n('min_free', c.min_free_bytes === null ? null : +(c.min_free_bytes / GB).toFixed(1), 0, 1e6, { step: 'any', placeholder: 'Decided by the size of the disk' }), 'When less is free, the oldest versions go first, and then new files are refused.'),
  h('details', h('summary', 'More'), h('div', { class: 'more' },
    field('Warn when a computer has not connected for (days)', n('silent_after_days', c.silent_after_days, 1, 3650, { required: true })),
    field('Read every file to find disk damage every (days)', n('scrub_interval_days', c.scrub_interval_days, 1, 3650, { required: true })),
    field('Keep activity for (days)', n('event_retention_days', c.event_retention_days, 30, 36500, { placeholder: 'For ever' })),
    field('More names and addresses of this server', h('input', { name: 'tls_names', value: c.tls_names.join(', '), disabled: !may }), 'The certificate covers these too.'),
    field('Addresses of your reverse proxy', h('input', { name: 'trusted_proxies', value: c.trusted_proxies.join(', '), disabled: !may }), 'Only if you use one. Its word is taken for where a request comes from.'),
    field('Check the security chip (TPM) of computers', h('select', { name: 'chip_check', disabled: !may }, [['on', 'Yes, if they have one'], ['required', 'Yes, and refuse computers without one'], ['off', 'No']].map(([a, b]) => h('option', { value: a, selected: a === c.chip_check }, b))), 'With it, a stolen copy of a computer’s sign-in is useless on any other computer.'),
    h('label.row', h('input', { type: 'checkbox', name: 'mdns', checked: c.mdns, disabled: !may }), 'Let computers on this network find the server by themselves'))),
  may && h('div.row.end', h('button.button.main', { type: 'submit' }, 'Save')));
  return f;
}

// Mail servers by the end of the address. Outlook and Hotmail are missing because they take no passwords from programs.
const MAIL = { 'gmail.com': ['smtp.gmail.com', 'https://myaccount.google.com/apppasswords'], 'googlemail.com': ['smtp.gmail.com', 'https://myaccount.google.com/apppasswords'], 'icloud.com': ['smtp.mail.me.com', 'https://account.apple.com', 587], 'me.com': ['smtp.mail.me.com', 'https://account.apple.com', 587],
  'yahoo.com': ['smtp.mail.yahoo.com', 'https://login.yahoo.com/account/security'], 'fastmail.com': ['smtp.fastmail.com', 'https://app.fastmail.com/settings/security'] };
const NTFY = 'https://ntfy.sh/';
const out = (href, text) => h('a', { href, target: '_blank', rel: 'noreferrer' }, text);

async function alerts() {
  const box = h('div.card');
  const load = async () => {
    const a = await api('GET', 'alerts'), { email, push, failed } = a;
    const row = (name, what, way, set, off) => h('div.row.between.spaced', h('div', h('b', name), h('div.small.soft', what ?? 'Off'), failed[way] && h('p.bad.small', `The last alert did not arrive. ${failed[way]}`)),
      h('div.row', button(what ? 'Change' : 'Set up', set), what && button('Turn off', () => attempt(() => api('PATCH', 'alerts', off), 'Turned off.').then(load))));
    box.replaceChildren();
    add(box, h('h2', 'Alerts'),
      h('p.soft', 'Trove writes to you when something is seriously wrong: a disk that is full, missing or damaging files, a computer that has gone silent or stopped syncing.'),
      row('Phone', push && `Through ntfy: ${push.url}`, 'phone', () => phone(push).then(ok => ok && load()), { push: null }),
      row('Email', email && `To ${email.to}`, 'email', () => mail(email).then(ok => ok && load()), { email: null }),
      (email || push) && h('p', button('Send a test', async () => { await test(); load(); })));
  };
  await load();
  return box;
}

async function test(way) {
  const r = await attempt(() => api('POST', 'alerts/test', {}));
  if (!r) return false;
  const all = Object.entries(r).filter(([k]) => k !== 'at' && (!way || k === way)), bad = all.filter(([, v]) => !v.sent);
  if (bad.length) toast(h('div', bad.map(([k, v]) => [h('b', `The ${k === 'phone' ? 'message to your phone' : 'email'} was not sent.`), h('div.small', v.error, v.hint && ` ${v.hint}`)])), true);
  else toast(`Sent. It should reach your ${all.map(([k]) => k === 'phone' ? 'phone' : 'inbox').join(' and ')} in a moment.`);
  return !bad.length;
}

// Whoever knows the name of a topic can read it, so it has to be one that nobody guesses.
const topic = () => 'trove-' + [...crypto.getRandomValues(new Uint8Array(14))].map(b => 'abcdefghjkmnpqrstuvwxyz234567890'[b & 31]).join('');

async function phone(now) {
  const url = now?.url ?? NTFY + topic(), name = h('b.mono', url.split('/').pop());
  const at = h('input', { name: 'url', value: url, required: true, oninput: e => { name.textContent = e.target.value.split('/').pop(); } });
  const ok = await form('Alerts on your phone', [
    h('ol', h('li', 'Install the free app ntfy on your phone, from ', out('https://apps.apple.com/app/id1625396347', 'the App Store'), ' or ', out('https://play.google.com/store/apps/details?id=io.heckel.ntfy', 'Google Play'), '. It needs no account.'),
      h('li', 'In the app, press + and enter this topic: ', h('div.row', name, button('Copy', () => copy(name.textContent))))),
    h('p.small.soft', 'Alerts pass through the ntfy.sh service. They name your folders and computers, but no files. Keep the topic to yourself, because whoever knows it can read them.'),
    h('details', h('summary', 'I run my own ntfy server'), field('Address of the topic', at)),
  ], 'Save and send a test', v => api('PATCH', 'alerts', { push: { url: v.url } }));
  if (ok) await test('phone');
  return ok;
}

async function mail(now) {
  const hint = h('p.small.soft'), more = h('details', { open: !!now && !Object.values(MAIL).some(m => m[0] === now.host) });
  const input = (name, value, props = {}) => h('input', { name, value: value ?? '', autocomplete: 'off', ...props });
  const host = input('host', now?.host, { required: true, placeholder: 'smtp.example.com' }), port = input('port', now?.port ?? 465, { type: 'number', min: '1', max: '65535', required: true });
  const guess = address => {
    const end = address.split('@')[1]?.toLowerCase(), m = MAIL[end];
    if (m) { host.value = m[0]; port.value = m[2] ?? 465; more.open = false; }
    else if (end?.includes('.')) more.open = true;
    hint.replaceChildren(...(m ? ['Your usual password does not work here. Make an app password for Trove ', out(m[1], 'in your account'), ' and enter it here. It needs two-step sign-in to be on.']
      : /^(outlook|hotmail|live|msn)\./.test(end ?? '') ? ['Outlook and Hotmail may refuse passwords from programs like Trove. If the test fails, use another address to send from, or alerts on your phone.'] : []));
  };
  const user = input('user', now?.user, { type: 'text', required: true, placeholder: 'you@example.com', onchange: e => guess(e.target.value.trim()) });
  if (now) guess(now.user), host.value = now.host, port.value = now.port;
  more.append(h('summary', 'Mail server'), h('div', { class: 'more' }, field('Server', host), field('Port', port, '465, or 587 for servers that want STARTTLS.'),
    field('Sender', input('from', now && now.from !== now.user ? now.from : '', { type: 'email', placeholder: 'The same address' }))));
  const ok = await form('Alerts by email', [
    h('p.small.soft', 'Trove sends the emails from a mailbox of yours, so it needs to sign in to it.'),
    field('Your email address', user), hint,
    field('App password', h('input', { type: 'password', name: 'password', autocomplete: 'new-password', required: !now?.password_set, placeholder: now?.password_set ? 'Unchanged' : '' })),
    field('Send alerts to', input('to', now && now.to !== now.user ? now.to : '', { type: 'email', placeholder: 'The same address' })), more,
  ], 'Save and send a test', v => {
    const { password, ...rest } = v;
    return api('PATCH', 'alerts', { email: { ...rest, port: +v.port, to: v.to || v.user, ...(password ? { password } : {}) } });
  });
  if (ok) await test('email');
  return ok;
}
