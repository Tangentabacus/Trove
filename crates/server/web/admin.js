// Everything about the server itself: health, computers, people, activity and settings.
import { api, all, h, add, icon, button, toast, attempt, dialog, confirm, form, field, menu, query, size, count, moment, ago, qr, newKey, copy, session, save } from '/lib.js';

const title = (main, text, ...more) => { document.title = `${text} – Trove`; add(main, h('div.head', h('h1.grow', text), ...more)); };
const card = (label, value, more, cls) => h('div.card', h('div.small.soft', label), h(`div.big${cls ? '.' + cls : ''}`, value), more && h('div.small.soft', more));

export async function overview(main, me) {
  const s = await api('GET', 'status');
  title(main, s.server_name);
  const notes = [];
  for (const d of s.silent_devices) notes.push(['warn', `${d.name} (${d.key_label}) has not connected since ${moment(d.last_seen_at)}. Its files are not being protected.`]);
  for (const f of s.missing_folders) notes.push(['bad', `The disk of ${f.name} is not there (${f.directory}). Syncing of that folder goes on by itself when it is back.`]);
  for (const d of s.disks.filter(d => d.low)) notes.push(['bad', `${d.path} is nearly full: ${size(d.free_bytes)} left. New files are refused until there is more than ${size(d.min_free_bytes)}.`]);
  if (s.damaged_files) notes.push(['bad', `${count(s.damaged_files, 'file')} on the server’s disk ${s.damaged_files === 1 ? 'is' : 'are'} damaged. They are repaired as soon as a computer with a good copy connects. Check the disk.`]);
  for (const f of s.indexing_folders) notes.push(['', `Trove is still reading ${f}.`]);
  add(main, notes.length ? h('div', notes.map(([c, t]) => h(`div.note${c ? '.' + c : ''}`, h('p', t)))) : h('div.note', h('p', 'Everything is in order.')));
  add(main, h('div.cards',
    card('Files', s.counts.files.toLocaleString(), size(s.files_bytes)), card('Computers', s.counts.devices, `${count(s.counts.keys, 'key')}`),
    card('Older versions', size(s.old_versions_bytes), 'removed by themselves in time'),
    card('Refused or failed today', s.last_24_hours.denied + s.last_24_hours.failed, h('a', { href: '#/activity?result=denied&result=failed' }, 'Show them'))));
  add(main, h('div.card', h('h2', 'Disks'), s.disks.map(d => h('div', { class: 'disk' }, h('div.row.between', h('span.mono', d.path), h('span.soft.small', `${size(d.free_bytes)} free of ${size(d.total_bytes)}`)),
    h('progress', { max: d.total_bytes, value: d.total_bytes - d.free_bytes, 'aria-label': `Use of ${d.path}` }), h('p.small.soft', d.holds.join(', '))))));
  const admin = me.scopes.includes('admin');
  add(main, h('div.card', h('h2', 'Backup'), h('p', `Last snapshot of the database: ${ago(s.last_snapshot_at)}. One is written every night.`),
    h('p.soft.small', 'To back everything up, copy these directories with any tool, hidden files included:'), h('pre', s.backup_paths.join('\n')),
    admin && h('p', button('Write a snapshot now', () => attempt(() => api('POST', 'snapshot', {}), 'The snapshot is written.')))));
  add(main, h('p.small.soft', `Trove ${s.version}, started ${ago(Date.now() - s.uptime_seconds * 1000)}. All files were last checked for damage: ${ago(s.last_scrub_at)}.`));
}

export async function connect() {
  const v = await attempt(() => api('POST', 'handoff', { kind: 'sync' }));
  if (!v) return;
  const code = await qr(v.link);
  await dialog(close => [h('h2', 'Connect a computer'), h('p', 'In Trove on the other computer, scan this or paste the link. It works once, for 10 minutes.'), code,
    h('code.secret.mono.small', v.link), h('div.actions', button('Copy the link', () => copy(v.link)), button('Done', () => close(), 'main'))]);
}

const state = (d, f) => f.state === 'stopped' ? ['bad', f.reason || 'Stopped'] : f.state === 'paused' ? ['warn', 'Paused'] : f.issues?.length ? ['warn', count(f.issues.length, 'item') + ' cannot sync']
  : f.behind || f.pending?.count ? ['', `${count((f.behind || 0) + (f.pending?.count || 0), 'change')} to go`] : ['good', 'Up to date'];

export async function devices(main, me) {
  title(main, 'Computers', button([icon('plus'), 'Connect a computer'], connect, 'main'));
  const box = h('div');
  add(main, box);
  const load = async () => {
    const list = (await all('devices')).filter(d => d.kind !== 'direct' && !d.revoked_at);
    const now = me.device.device_id, computers = list.filter(d => d.kind === 'sync'), pages = list.filter(d => d.kind === 'browser');
    const row = d => h('div.card', h('div.row.between', h('div.row', icon(d.kind === 'sync' ? 'laptop' : 'list'), h('b', d.name), d.device_id === now && h('span.tag.good', 'This page'), d.shared && h('span.tag', 'Shared computer')),
      (d.key_id === me.key_id || me.scopes.includes('admin')) && button(icon('more'), e => menu(e.currentTarget, [
        ['Rename', () => form('Rename', field('Name', h('input', { name: 'name', value: d.name, required: true })), 'Rename', v => api('PATCH', `devices/${d.device_id}`, v)).then(ok => ok && load())],
        ['Cut off', async () => {
          if (await confirm(`Cut off ${d.name}?`, ['It stops syncing at once, and so does everything that was connected through it.', 'Files that are already on it stay there, because the server cannot reach into it.'], 'Cut off')
            && await attempt(() => api('DELETE', `devices/${d.device_id}`), `${d.name} is cut off.`)) load();
        }, 'bad']]), 'plain', { 'aria-label': `Actions for ${d.name}` })),
    h('div.small.soft', [d.key_label, d.platform, `seen ${ago(d.last_seen_at)}`, d.last_ip].filter(Boolean).join(' · ')),
    d.folders.length > 0 && h('table', d.folders.map(f => { const [c, t] = state(d, f); return h('tr', h('td', f.name), h('td', h(`span.tag${c ? '.' + c : ''}`, t), f.issues?.length > 0 && h('details', h('summary.small', 'Show'), f.issues.map(i => h('p.small', h('span.mono', i.path ?? ''), ' ', i.detail ?? i.issue)))), h('td.small.soft', f.synced_at ? `in step ${ago(f.synced_at)}` : '')); })));
    box.replaceChildren(...(computers.length ? computers.map(row) : [h('div.card.empty', icon('laptop'), h('p', 'No computer is connected yet.'))]), ...(pages.length ? [h('h2', 'Open browser pages'), ...pages.map(row)] : []));
  };
  await load();
}

const SCOPES = [['admin', 'Run the server', 'Keys, folders, settings. Not the right to read files.'], ['audit.read', 'See everything that happens', 'All events, computers and folders. No file contents.'],
  ['folders.create', 'Create folders', 'For people who sync their own Desktop and Documents.'], ['config.write', 'Change settings', '']];
const scopeBoxes = now => h('fieldset.plain', h('legend', 'May also'), SCOPES.map(([v, t, more]) => h('label.choice', h('input', { type: 'checkbox', name: 'scopes', value: v, checked: now.includes(v) }), h('span', t, more && h('span.hint', more)))));
const ticked = () => [...document.querySelectorAll('dialog[open] input[name=scopes]:checked')].map(i => i.value);

async function handOver(made, about) {
  const code = await qr(made.pairing_link);
  await dialog(close => [h('h2', `The key for ${made.label}`), newKey(made, about), h('p.soft.small', 'Or scan this in Trove on the computer:'), code, h('p.warn', 'The key is shown only now.'), h('div.actions', button('It is saved', () => close(), 'main'))]);
}

export async function people(main, me, folders) {
  const admin = me.scopes.includes('admin');
  title(main, 'Keys', admin && button([icon('plus'), 'New key'], () => make(), 'main'));
  add(main, h('p.soft', 'Each person, program or agent has a key. It is what they sign in with, and it decides what they may do.'));
  const box = h('div');
  add(main, box);
  const make = async () => {
    const v = await form('New key', [
      field('Who or what is it for?', h('input', { name: 'label', required: true, placeholder: 'Vera', autocomplete: 'off' })),
      folders.length > 0 && h('fieldset.plain', h('legend', 'Folders'), h('table', folders.map(f => h('tr', h('td', f.name), h('td', h('select', { name: `role ${f.folder_id}`, 'aria-label': `Role on ${f.name}` },
        [['', 'No access'], ['viewer', 'Can look'], ['editor', 'Can change files'], ['owner', 'Can manage']].map(([a, b]) => h('option', { value: a }, b)))))))),
      scopeBoxes([]),
    ], 'Create', v => api('POST', 'keys', { label: v.label, scopes: ticked(), access: folders.filter(f => v[`role ${f.folder_id}`]).map(f => ({ folder_id: f.folder_id, role: v[`role ${f.folder_id}`] })) }));
    if (v?.secret) { await handOver(v, `Give this to ${v.label}. It is like a password.`); load(); }
  };
  const load = async () => {
    const list = await all('keys');
    box.replaceChildren(...list.filter(k => !k.revoked_at).map(k => h('div.card', h('div.row.between', h('div.row', icon('key'), h('b', k.label), k.key_id === me.key_id && h('span.tag.good', 'You'), k.scopes.map(s => h('span.tag', SCOPES.find(x => x[0] === s)?.[1] ?? s))),
      admin && button(icon('more'), e => menu(e.currentTarget, [
        ['Change', () => form(`Change ${k.label}`, [field('Name', h('input', { name: 'label', value: k.label, required: true })), scopeBoxes(k.scopes)], 'Save', v => api('PATCH', `keys/${k.key_id}`, { label: v.label, scopes: ticked() })).then(ok => ok && load())],
        ['Replace the key', () => roll(k)],
        ['Revoke', async () => {
          if (await confirm(`Revoke the key of ${k.label}?`, [`${k.device_count ? `${count(k.device_count, 'device')} stop${k.device_count === 1 ? 's' : ''} at once. ` : ''}This cannot be undone.`, 'Files that are already on those computers stay there.'], 'Revoke')
            && await attempt(() => api('DELETE', `keys/${k.key_id}`), 'The key is revoked.')) load();
        }, 'bad']]), 'plain', { 'aria-label': `Actions for ${k.label}` })),
    h('div.small.soft', [k.access.map(a => `${a.name} (${a.role})`).join(', ') || 'No folders', count(k.device_count, 'device'), `used ${ago(k.last_used_at)}`].join(' · ')))));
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
    if (!before) list.replaceChildren(h('p.empty.small', 'Looking…'));
    const v = await attempt(() => api('GET', `events${path({ limit: 100, before })}`));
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
  if (me.scopes.includes('admin') || me.scopes.includes('audit.read') || me.scopes.includes('config.write')) {
    const c = await api('GET', 'config').catch(() => null);
    if (c) add(main, serverSettings(c, me.scopes.includes('admin') || me.scopes.includes('config.write')));
  }
  add(main, h('div.card', h('h2', 'You'), h('p', `You are signed in as ${me.label}.`),
    h('p.soft.small', 'Closing this tab signs you out here. Your computers stay connected.'), button([icon('out'), 'Sign out'], async () => {
      await api('DELETE', `devices/${me.device.device_id}`).catch(() => {});
      session.token = null;
      location.reload();
    })));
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
        tls_names: list(v.tls_names), trusted_proxies: list(v.trusted_proxies), mdns: f.elements.mdns.checked,
      };
      const changed = Object.fromEntries(Object.entries(want).filter(([k, x]) => JSON.stringify(x) !== JSON.stringify(c[k]) && !(k === 'min_free_bytes' && c[k] && x && Math.abs(x - c[k]) < GB / 20)));
      if (!Object.keys(changed).length) return toast('Nothing has changed.');
      if (changed.retention_days < c.retention_days && !await confirm('Keep old files for a shorter time?', `Older versions and deleted files of more than ${count(changed.retention_days, 'day')} ago are destroyed within a minute. This cannot be undone.`, 'Shorten')) return;
      if (changed.event_retention_days && !await confirm('Delete old activity?', `Everything in the log older than ${count(changed.event_retention_days, 'day')} is deleted, and so on every day from now on.`, 'Delete old activity')) return;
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
    h('label.row', h('input', { type: 'checkbox', name: 'mdns', checked: c.mdns, disabled: !may }), 'Let computers on this network find the server by themselves'))),
  may && h('div.row.end', h('button.button.main', { type: 'submit' }, 'Save')));
  return f;
}
