// Everybody who uses this server: the list, a page for each, and their computers.
import { ALL, deploy, state, title } from '/admin.js';
import { ROLES } from '/share.js';
import { api, all, h, add, icon, button, toast, attempt, dialog, confirm, form, field, menu, size, count, moment, ago, date, newKey, person } from '/lib.js';

const COLORS = ['teal', 'blue', 'indigo', 'purple', 'pink', 'red', 'orange', 'amber', 'green', 'slate'];
const RIGHTS = [['audit.read', 'See everything that happens', 'All events, computers and folders. No file contents.'],
  ['folders.create', 'Create folders', 'For people who sync their own Desktop and Documents.'], ['config.write', 'Change settings', 'Those that an admin can change too.']];
const rights = now => h('fieldset.plain', h('legend', 'May also'), RIGHTS.map(([v, t, more]) => h('label.choice', h('input', { type: 'checkbox', name: 'scopes', value: v, checked: now.includes(v) }), h('span', t, h('span.hint', more)))));
const ticked = () => [...document.querySelectorAll('dialog[open] input[name=scopes]:checked')].map(i => i.value);
const roles = (now, none, props) => h('select', props, h('option', { value: '' }, none), ROLES.map(([v, t]) => h('option', { value: v, selected: v === now }, t)));

const tag = k => k.role === 'super' ? h('span.tag.good', 'Super admin') : k.role === 'admin' && h('span.tag.good', 'Admin');
const admin = me => me.scopes.includes('admin');
// Only the super admin may change another admin. The server decides; this only leaves out what it would refuse.
const may = (me, k) => admin(me) && (me.top || k.role === 'user' || k.key_id === me.key_id) && (k.role !== 'super' || me.role === 'super');

async function handOver(made, about, own) {
  await dialog(close => [h('h2', `The key for ${made.label}`), newKey(made, about), !own && h('p.soft.small.spaced', `A person opens ${location.origin} and signs in with it, and connects their computers from there. A program sends it along with its requests.`),
    h('p.warn', 'The key is shown only now.'), h('div.actions', button('It is saved', () => close(), 'main'))]);
}

const groupField = (now, groups) => field('Group', h('input', { name: 'group', value: now ?? '', list: 'groups', maxlength: '100', autocomplete: 'off', placeholder: 'None' }), 'Such as Family or Office. Users with the same word here are listed together.');
const groupList = groups => h('datalist', { id: 'groups' }, groups.map(g => h('option', { value: g })));

async function edit(k, groups, done) {
  const ok = await form(`Change ${k.label}`, [
    field('Name', h('input', { name: 'label', value: k.label, required: true, maxlength: '100', autocomplete: 'off' })),
    k.role !== 'super' && [groupField(k.group), groupList(groups)],
    h('fieldset.plain', h('legend', 'Color'), h('div.swatches', COLORS.map(c => h('input', { type: 'radio', name: 'color', value: c, checked: c === k.color, class: `who-${c}`, 'aria-label': c, title: c })))),
    k.role === 'user' && rights(k.scopes),
  ], 'Save', v => {
    const want = { label: v.label, color: v.color, ...(k.role !== 'super' && { group: v.group.trim() || null }), ...(k.role === 'user' && { scopes: ticked() }) };
    const same = (a, b) => JSON.stringify([a].flat().sort()) === JSON.stringify([b].flat().sort());
    const changed = Object.fromEntries(Object.entries(want).filter(([n, x]) => !same(x, k[n])));
    return Object.keys(changed).length ? api('PATCH', `keys/${k.key_id}`, changed) : true;
  });
  if (ok) done();
}

async function roll(me, k, done) {
  const top = k.role === 'super';
  const v = await form(`Replace the key of ${k.label}`, [h('p', 'The old key stops working, and there is a new one. Use this if the key may have been seen by someone else.'),
    !top && [h('label.choice', h('input', { type: 'radio', name: 'how', value: '', checked: true }), h('span', 'Computers stay connected', h('span.hint', 'Only the key itself changes.'))),
      h('label.choice', h('input', { type: 'radio', name: 'how', value: 'all' }), h('span', 'Cut off all its computers as well', h('span.hint', 'If the key was stolen. Each has to be connected again.')))]], 'Replace',
  v => api('POST', `keys/${k.key_id}/roll`, { revoke_devices: v.how === 'all' }));
  if (v?.secret) { await handOver(top ? { ...v, pairing_link: null } : v, 'This is the new key.', top); done(); }
}

// What can be done with a user. `gone` runs after the user was removed.
function actions(me, k, groups, done, gone = done) {
  if (!may(me, k)) return [];
  const mine = k.key_id === me.key_id, at = `keys/${k.key_id}`;
  const role = async on => {
    const [title, text] = on ? [`Make ${k.label} an admin?`, ['An admin sees and manages all users, computers and files on this server. Their own folders and computers stay as they are.', me.super_admin ? 'They cannot change other admins or you, nor what protects the server. That stays with the super admin.' : 'Until this server has a super admin, they can also change other admins, you included.']]
      : [`Take the admin role from ${k.label}?`, ['They keep their own folders and computers, and no longer see those of others.']];
    const scopes = on ? [...k.scopes, 'admin'] : k.scopes.filter(s => s !== 'admin');
    if (await confirm(title, text, on ? 'Make admin' : 'Take it away', !on) && await attempt(() => api('PATCH', at, { scopes }), on ? `${k.label} is an admin now.` : `${k.label} is no longer an admin.`)) done();
  };
  return [
    ['Change', () => edit(k, groups, done)],
    me.top && k.role === 'user' && ['Make an admin', () => role(true)],
    me.top && k.role === 'admin' && ['Take away the admin role', () => role(false)],
    ['Replace the key', () => roll(me, k, done)],
    k.code_since && !mine && ['Turn off phone codes', async () => {
      if (await confirm(`Turn off the codes of ${k.label}?`, ['For somebody who lost their phone. Their key alone is then enough to sign in, until they turn codes on again.', 'Make sure that it is really them who asks.'], 'Turn off') && await attempt(() => api('DELETE', `${at}/code`), 'The codes are off.')) done();
    }],
    k.role === 'user' && !k.scopes.length && k.access.length > 0 && ['Link for many computers', () => deploy(me, k)],
    k.deploy_link_since && ['End the link', async () => {
      if (await confirm(`End the link for ${k.label}?`, ['No other computer can connect with it. Those that are connected go on as before.', 'If Intune still uses it, new computers there will not get Trove until you give it a new link.'], 'End the link')
        && await attempt(() => api('DELETE', `${at}/deploy-link`), 'The link has ended.')) done();
    }],
    k.role !== 'super' && ['Remove', async () => {
      if (await confirm(`Remove ${k.label}?`, [`Their key stops working${k.device_count ? ` and ${count(k.device_count, 'device')} stop${k.device_count === 1 ? 's' : ''} syncing` : ''} at once. This cannot be undone.`, 'All files stay, on this server and on those computers.'], 'Remove')
        && await attempt(() => api('DELETE', at), `${k.label} is removed.`)) gone();
    }, 'bad'],
  ].filter(Boolean);
}

const device = (d, me, done) => h('div.device', h('div.row.between', h('div.row', icon(d.kind === 'sync' ? 'laptop' : 'list'), h('b', d.name), d.device_id === me.device.device_id && h('span.tag.good', 'This page'), d.shared && h('span.tag', 'Shared computer'), d.chip_since && h('span.tag', { title: 'It proves with its security chip that it is this computer. A copy of its disk cannot sign in.' }, 'Verified by its chip')),
  (d.key_id === me.key_id || (admin(me) && d.free)) && button(icon('more'), e => menu(e.currentTarget, [
    ['Rename', () => form('Rename', field('Name', h('input', { name: 'name', value: d.name, required: true })), 'Rename', v => api('PATCH', `devices/${d.device_id}`, v)).then(ok => ok && done())],
    admin(me) && d.chip_since && ['Reset its security chip', async () => {
      if (await confirm(`Reset the security chip of ${d.name}?`, ['Do this if the computer was repaired or its chip was cleared, and Trove asks for the key there. It goes on by itself within a few minutes, without the key.', 'If the computer may have been stolen or its disk copied, cut it off instead. After a reset, the first one that comes with its sign-in is taken for the right one.'], 'Reset')
        && await attempt(() => api('DELETE', `devices/${d.device_id}/chip`), `The chip of ${d.name} is reset.`)) done();
    }],
    ['Cut off', async () => {
      if (await confirm(`Cut off ${d.name}?`, ['It stops syncing at once, and so does everything that was connected through it.', 'Files that are already on it stay there, because the server cannot reach into it.'], 'Cut off')
        && await attempt(() => api('DELETE', `devices/${d.device_id}`), `${d.name} is cut off.`)) done();
    }, 'bad']]), 'plain', { 'aria-label': `Actions for ${d.name}` })),
h('div.small.soft', [d.platform, `seen ${ago(d.last_seen_at)}`, d.last_ip].filter(Boolean).join(' · ')),
d.folders.length > 0 && h('table', d.folders.map(f => { const [c, t] = state(d, f); return h('tr', h('td', f.name), h('td', h(`span.tag${c ? '.' + c : ''}`, t), f.issues?.length > 0 && h('details', h('summary.small', 'Show'), f.issues.map(i => h('p.small', h('span.mono', i.path ?? ''), ' ', i.detail ?? i.issue)))), h('td.small.soft', f.synced_at ? `in step ${ago(f.synced_at)}` : '')); })));
const owned = (me, k, devices) => devices.filter(d => d.key_id === k.key_id && !d.revoked_at).map(d => ({ ...d, free: may(me, k) }));
const pages = (some, me, done) => some.length > 0 && h('details.device', h('summary.small', count(some.length, 'open browser page')), some.map(d => device(d, me, done)));
const trouble = d => d.folders.some(f => f.state === 'stopped' || f.issues?.some(i => i.issue !== 'conflict'));

// The name proves nothing. The code does, because the admin gets it from the person and not from the request.
async function approve(me, r, keys, done) {
  const some = keys.filter(k => may(me, k) && k.role !== 'super'), like = some.find(k => k.label.toLowerCase() === r.name.trim().toLowerCase());
  const ok = await form(`A new key for ${r.name}`, [
    h('p', 'Anybody can type a name, so make sure that it is really them. Call them on a number you already had, or meet them, and ask for the code on their screen.'),
    field('Which key did they lose?', h('select', { name: 'key_id', required: true }, h('option', { value: '' }, 'Choose'), some.map(k => h('option', { value: k.key_id, selected: k === like }, k.role === 'admin' ? `${k.label} (admin)` : k.label)))),
    some.length < keys.filter(k => k.role !== 'super').length && h('p.small.soft', 'Other admins are not listed. Only the super admin can give them a new key.'),
    field('Code on their screen', h('input.mono', { name: 'code', required: true, inputmode: 'numeric', autocomplete: 'off', placeholder: '123 456', maxlength: '9' })),
    h('p.small.soft', 'The new key appears on their screen, not here. The old one stops working then. Their computers stay connected.'),
  ], 'Give a new key', v => api('POST', `key-requests/${r.request_id}/approve`, v));
  if (ok) { toast('Approved. The new key is on their screen.'); done(); }
}

// On a server from before 0.7. Nothing changes until the key is saved.
async function superAdmin() {
  const { secret } = await attempt(() => api('POST', 'super-admin', {})) ?? {};
  if (!secret) return;
  const made = await dialog(close => {
    const error = h('p.bad', { hidden: true, role: 'alert' });
    return h('form', { onsubmit: async e => {
      e.preventDefault();
      try { close(await api('POST', 'super-admin', { key: secret })); } catch (x) { error.textContent = x.message; error.hidden = false; }
    } }, h('h2', 'The key of the super admin'), newKey({ label: 'the super admin', secret }, 'Save it in a password manager, or print it and lock it away. You need it only now and then.'),
    h('p.spaced', 'When you sign in with it the first time, you add your phone. After that, it takes the key and a code from the phone.'),
    h('label.row.spaced', h('input', { type: 'checkbox', required: true }), 'I have saved the key'), error,
    h('div.actions', button('Cancel', () => close()), h('button.button.main', { type: 'submit' }, 'Turn it on')));
  });
  if (made) { toast('This server has a super admin now. You are an admin, as before.'); dispatchEvent(new Event('changed')); }
}
const offer = () => h('div.card', h('h2', 'New: a super admin'),
  h('p', 'One extra user that only runs the server. It has no files and no computers, and signs in with a key and a code from a phone. Only it can make somebody an admin, change or remove an admin, and change the backup and what protects the server.'),
  h('p', 'You and the other admins keep your keys, files and computers, and go on managing users and files. If a key of yours is ever stolen, whoever has it cannot lock you out.'),
  button('Set up the super admin', superAdmin, 'main'));

export async function users(main, me, folders) {
  const groupsOf = keys => [...new Set(keys.map(k => k.group).filter(Boolean))].sort((a, b) => a.localeCompare(b));
  const urgent = h('div'), list = h('div'), search = h('input', { type: 'search', placeholder: 'A name or a group', 'aria-label': 'Search users', oninput: () => draw() });
  let keys = [], devices = [], groups = [];
  title(main, 'Users', h('div.search', icon('search'), search), admin(me) && button([icon('plus'), 'New user'], () => make(), 'main'));
  add(main, urgent, list);
  const make = async () => {
    const v = await form('New user', [
      field('Who or what is it for?', h('input', { name: 'label', required: true, placeholder: 'Vera', autocomplete: 'off', maxlength: '100' })),
      groupField(), groupList(groups),
      folders.length > 0 && h('fieldset.plain', h('legend', 'Folders'), h('table', folders.map(f => h('tr', h('td', f.name), h('td', roles('', 'No access', { name: `role ${f.folder_id}`, 'aria-label': `Role on ${f.name}` })))))),
      rights([]),
    ], 'Create', async v => {
      const made = await api('POST', 'keys', { label: v.label, scopes: ticked(), access: folders.filter(f => v[`role ${f.folder_id}`]).map(f => ({ folder_id: f.folder_id, role: v[`role ${f.folder_id}`] })) });
      // The key is there now and is shown only once, whatever happens to its group.
      if (v.group.trim()) await attempt(() => api('PATCH', `keys/${made.key_id}`, { group: v.group.trim() }));
      return made;
    });
    if (v?.secret) { await handOver(v, `This is for ${v.label} only. It is like a password.`); load(); }
  };
  const row = k => {
    const own = devices.filter(d => d.key_id === k.key_id && !d.revoked_at && d.kind === 'sync'), bad = own.filter(trouble).length, todo = actions(me, k, groups, load);
    return h('div.user', h('div', h('div.row', person(k), tag(k), k.key_id === me.key_id && h('span.tag', 'You'), bad > 0 && h('span.tag.warn', `${count(bad, 'computer')} with a problem`)),
      h('div.small.soft.cut', k.role === 'super' ? 'Runs the server. No files of its own.' : k.access.length ? k.access.map(a => a.name).join(', ') : 'No folders')),
    h('span.small.soft', own.length ? count(own.length, 'computer') : ''), h('span.small.soft', k.last_used_at ? `used ${ago(k.last_used_at)}` : 'never used'),
    todo.length ? button(icon('more'), e => menu(e.currentTarget, todo), 'plain', { 'aria-label': `Actions for ${k.label}` }) : h('span'));
  };
  const rename = g => form(`Rename the group ${g}`, field('Name', h('input', { name: 'to', value: g, required: true, maxlength: '100' })), 'Rename', v => api('POST', 'groups/rename', { from: g, to: v.to })).then(ok => ok && load());
  const dissolve = async g => { if (await confirm(`Dissolve the group ${g}?`, 'Its users stay as they are. They are only no longer listed together.', 'Dissolve', false) && await attempt(() => api('POST', 'groups/rename', { from: g, to: null }))) load(); };
  const draw = () => {
    const q = search.value.trim().toLowerCase(), shown = keys.filter(k => !q || `${k.label} ${k.group ?? ''}`.toLowerCase().includes(q));
    const some = shown.filter(k => k.role !== 'super'), used = groupsOf(some), rest = some.filter(k => !k.group), top = shown.filter(k => k.role === 'super');
    const part = (name, all, g) => all.length > 0 && h('section.group', name && h('div.row', h('h2', name), h('span.small.soft', all.length), g && admin(me) && button(icon('more'), e => menu(e.currentTarget, [['Rename the group', () => rename(g)], ['Dissolve the group', () => dissolve(g)]]), 'plain', { 'aria-label': `Actions for the group ${g}` })), h('div.list', all.map(row)));
    list.replaceChildren();
    add(list, used.map(g => part(g, some.filter(k => k.group === g), g)), part(used.length > 0 && 'No group', rest), part('Runs the server', top), !shown.length && h('p.empty', 'Nobody has that name.'));
  };
  const load = async () => {
    const [k, d, requests] = await Promise.all([all('keys'), all('devices'), admin(me) ? all('key-requests') : []]);
    keys = k.filter(k => !k.revoked_at).sort((a, b) => a.label.localeCompare(b.label));
    [devices, groups] = [d, groupsOf(keys)];
    urgent.replaceChildren();
    const refuse = async () => {
      if (!await confirm(`Dismiss all ${requests.length} requests?`, 'Anybody on your network can ask for a new key. Whoever really lost theirs has to ask again.', 'Dismiss all')) return;
      await attempt(async () => { for (const r of requests) await api('DELETE', `key-requests/${r.request_id}`); }, 'Dismissed.');
      load();
    };
    add(urgent, requests.length > 2 && h('div.row', h('b.grow', `${requests.length} requests for a new key`), button('Dismiss all', refuse)), requests.map(r => h('div.note.warn', h('p', h('b', `${r.name} asked for a new key`), h('span.small.soft', ` ${ago(r.created_at)}${r.ip ? `, from ${r.ip}` : ''}`)),
      h('div.row', button('Give a new key', () => approve(me, r, keys, load), 'main'), button('Dismiss', async () => { if (await attempt(() => api('DELETE', `key-requests/${r.request_id}`), 'Dismissed.')) load(); })))),
    admin(me) && !me.super_admin && offer());
    draw();
  };
  await load();
}

export async function user(main, me, id, folders) {
  const [k, keys, events, use] = await Promise.all([api('GET', `keys/${id}`), all('keys'), api('GET', `events?key_id=${encodeURIComponent(id)}&limit=12&${ALL}`), api('GET', `usage?hours=720&key_id=${encodeURIComponent(id)}`)]);
  const again = () => dispatchEvent(new Event('hashchange')), groups = [...new Set(keys.map(k => k.group).filter(Boolean))].sort();
  const mine = k.key_id === me.key_id, top = k.role === 'super', todo = actions(me, k, groups, again, () => { location.hash = '#/users'; });
  const look = new Map(keys.map(x => [x.key_id, x])), who = p => person(look.get(p.key_id) ?? p);
  const own = owned(me, k, k.devices), computers = own.filter(d => d.kind === 'sync'), open = own.filter(d => d.kind === 'browser');
  document.title = `${k.label} – Trove`;
  add(main, h('p.small', h('a', { href: '#/users' }, 'Users')),
    h('div.head', h('h1', person(k, { link: false })), tag(k), k.group && h('span.tag', k.group), k.deploy_link_since && h('span.tag', 'Link for many computers'), k.revoked_at && h('span.tag.bad', 'Removed'), h('span.grow'),
      !k.revoked_at && todo.length > 0 && [button('Change', todo[0][1]), button('More', e => menu(e.currentTarget, todo.slice(1)))]),
    !k.revoked_at && !todo.length && admin(me) && h('p.note', 'Only the super admin can change another admin.'));
  const held = k.access.map(a => ({ ...a, folder: folders.find(f => f.folder_id === a.folder_id) })), sum = held.reduce((n, a) => n + (a.folder?.size ?? 0), 0);
  const card = (label, value, more) => h('div.card', h('div.small.soft', label), h('div.big', value), more && h('div.small.soft', more));
  const stuck = computers.filter(trouble).length;
  add(main, h('div.cards',
    card('Last used', k.last_used_at ? ago(k.last_used_at) : 'Never', `User since ${date(k.created_at)}`),
    !top && card('Files in their folders', held.reduce((n, a) => n + (a.folder?.files ?? 0), 0).toLocaleString(), size(sum)),
    !top && card('Computers', computers.length, stuck ? `${stuck} with a problem` : computers.length ? 'No problems' : ''),
    !top && card('Moved in 30 days', size(use.total.upload_bytes + use.total.download_bytes), `${size(use.total.upload_bytes)} up, ${size(use.total.download_bytes)} down`),
    card('Signs in with', k.code_since ? 'Key and phone' : 'Key', `Key from ${date(k.secret_since)}${k.code_since ? `, phone from ${date(k.code_since)}` : ''}`)));

  if (!top) {
    // An admin gives access to folders. Everybody else only sees it.
    const set = (f, role) => attempt(() => role ? api('PUT', `folders/${f}/access/${id}`, { role }) : api('DELETE', `folders/${f}/access/${id}`), 'Saved.').then(again);
    const left = folders.filter(f => !held.some(a => a.folder_id === f.folder_id)), can = admin(me) && !k.revoked_at;
    const which = h('select', { 'aria-label': 'Folder', required: true }, h('option', { value: '' }, 'Choose a folder'), left.map(f => h('option', { value: f.folder_id }, f.name))), role = h('select', { 'aria-label': 'What they may do' }, ROLES.map(([v, t]) => h('option', { value: v }, t)));
    add(main, h('div.card', h('h2', 'Folders'), k.role === 'admin' && h('p.small.soft', 'As an admin, they can also look into every other folder.'),
      held.length ? h('table', h('tr', h('th', 'Folder'), h('th', 'May'), h('th', 'Files'), h('th.wide', 'Also used by')), held.map(a => h('tr', h('td', h('a', { href: `#/files/${a.folder_id}` }, a.name)),
        h('td', can ? roles(a.role, 'No access', { 'aria-label': `Role on ${a.name}`, class: 'auto', onchange: async e => {
          if (!e.target.value && !await confirm(`Take ${a.name} away from ${k.label}?`, 'Their computers stop syncing it. Files that are already there stay there.', 'Take it away')) return again();
          set(a.folder_id, e.target.value);
        } }) : ROLES.find(r => r[0] === a.role)?.[1]), h('td.small.soft', a.folder ? `${count(a.folder.files, 'file')}, ${size(a.folder.size)}` : ''),
        h('td.wide', h('div.row', (a.folder?.people ?? []).filter(p => p.key_id !== id).map(p => person(p))))))) : h('p.soft', 'No folders yet.'),
      can && left.length > 0 && h('form.row.spaced', { onsubmit: e => { e.preventDefault(); set(which.value, role.value); } }, which, role, h('button.button', { type: 'submit' }, 'Give access'))));
    const shares = (name, some, other) => some.length > 0 && h('div.card', h('h2', name), h('table', some.map(s => h('tr', h('td', s.name ?? s.folder_name, s.name && h('div.small.soft', `in ${s.folder_name}`)), h('td', other(s)), h('td.small.soft', `${ROLES.find(r => r[0] === s.role)[1]}${s.download ? '' : ', no download'}`), h('td.small.soft', ago(s.shared_at))))));
    add(main, shares('Shared with them one by one', k.shared_with, s => ['by ', who(s.by)]), shares('Shared by them', k.shares, s => ['with ', who(s.with)]),
      h('div.card', h('h2', 'Computers'), computers.length ? computers.map(d => device(d, me, again)) : h('p.soft', mine ? ['No computer yet. ', h('a', { href: '#/connect' }, 'Connect one')] : 'No computer yet.'), pages(open, me, again)));
  } else add(main, h('div.card', h('h2', 'What it is for'), h('p', 'It runs the server and has no files or computers. Only it can make somebody an admin, change or remove an admin, and change the backup, access away from home and what protects the server.'),
    h('p.small.soft', 'If its key or its phone is lost, enter this on the machine that runs Trove: ', h('span.mono', 'docker exec trove /trove-server recover-super-admin')), pages(open, me, again)));
  add(main, h('div.card', h('h2', 'Latest activity'), events.items.length ? h('table', events.items.map(e => h('tr', h('td.small.soft', { title: moment(e.at) }, ago(e.at)), h('td', h('span', { class: e.result === 'failed' || e.result === 'denied' ? 'bad' : '' }, e.message))))) : h('p.soft', 'Nothing yet.'),
    h('p', h('a', { href: `#/activity?key_id=${id}` }, 'All of their activity'))));
}

const why = open => h('details.card', { open }, h('summary', h('b', 'How keys and computers work')), h('div.cards.spaced',
  h('div', h('h2', icon('key'), ' A key is a person'), h('p', 'You sign in with it, and it decides which folders you may open. Keep it in a password manager. Programs that work with Trove have one too. Whoever runs this server can look into every folder.')),
  h('div', h('h2', icon('laptop'), ' A computer has its own pass'), h('p', 'It gets one when you connect it, and keeps it by itself. You never see it or type it. It opens the same folders as your key. Where the computer has a security chip, the pass works only together with that chip, so nobody can use a copy of it.'))),
h('p', h('b', 'Why both? '), 'If a laptop is lost, you cut off that laptop and whatever was connected from it. Your key and your other computers go on as before. Whoever has the laptop never gets your key, and cannot run this server with it. And you can replace your key without connecting every computer again.'));

// Everybody's computers for those who may see them, and otherwise one's own.
export async function computers(main, me) {
  const wide = admin(me) || me.scopes.includes('audit.read'), box = h('div'), about = h('div');
  title(main, 'Computers', h('a.button.main', { href: '#/connect' }, icon('plus'), 'Connect a computer'));
  add(main, about, box);
  const load = async () => {
    const [keys, devices] = await Promise.all([wide ? all('keys') : [me], all('devices')]);
    const some = keys.filter(k => !k.revoked_at).map(k => [k, owned(me, k, devices)]).filter(([k, d]) => k.role !== 'super' && (k.key_id === me.key_id || d.some(d => d.kind === 'sync')));
    if (!about.firstChild) about.append(why(!wide && devices.filter(d => d.kind === 'sync' && !d.revoked_at).length < 2));
    some.sort(([a], [b]) => (b.key_id === me.key_id) - (a.key_id === me.key_id) || a.label.localeCompare(b.label));
    box.replaceChildren(...some.map(([k, own]) => {
      const sync = own.filter(d => d.kind === 'sync');
      return h('div.card', h('div.row', wide ? person(k) : [icon('key'), h('b', k.label)], k.key_id === me.key_id && h('span.tag.good', 'You')),
        !wide && h('div.small.soft', k.access.length ? k.access.map(a => `${a.name} (${ROLES.find(r => r[0] === a.role)[1].toLowerCase()})`).join(', ') : 'No folders'),
        h('div.devices', sync.length ? sync.map(d => device(d, me, load)) : h('p.device.small.soft', 'No computer yet. ', h('a', { href: '#/connect' }, 'Connect one')), pages(own.filter(d => d.kind === 'browser'), me, load)));
    }));
    if (!some.length) box.append(h('p.empty', 'No computer is connected yet.'));
  };
  await load();
}
