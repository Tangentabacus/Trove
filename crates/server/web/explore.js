// Everybody's files, for an admin: whose they are, who changed them, and tools to look into them and change them.
import { api, all, h, add, icon, button, toast, attempt, form, field, menu, query, size, count, moment, ago, person, enc, loading } from '/lib.js';
import { filesView, download, versions, history } from '/files.js';
import { preview, edit, canEdit } from '/preview.js';

const RIGHTS = { viewer: 'can look', editor: 'can change files', owner: 'owner' };
const KINDS = [['', 'Any kind'], ['picture', 'Pictures'], ['film', 'Films'], ['sound', 'Sound'], ['document', 'Documents'], ['archive', 'Archives']];
const SINCE = [['', 'Any time'], ['1', 'Last 24 hours'], ['7', 'Last 7 days'], ['30', 'Last 30 days'], ['365', 'Last year']];
const LARGER = [['', 'Any size'], ['1e7', 'Over 10 MB'], ['1e8', 'Over 100 MB'], ['1e9', 'Over 1 GB']];
const SORTS = [['', 'Latest change first'], ['name', 'By name'], ['size', 'Largest first']];
const PICTURE = /\.(jpe?g|png|gif|webp|avif|bmp)$/i;

const owners = f => (f.people ?? []).filter(p => p.role === 'owner');
const color = f => owners(f).length === 1 ? `who-${owners(f)[0].color}` : '';
const names = list => list.length ? list.flatMap((p, i) => [i > 0 && ', ', person(p)]) : h('span.soft', 'Nobody yet');
const belongs = f => h('span.whose', 'Belongs to ', names(owners(f)));
const act = (e, load, folder) => canEdit(e) && ['Edit', () => change(e, load, folder)];
const change = (e, load, folder) => edit(e, { saved: load, note: `${folder.name} belongs to ${owners(folder).map(p => p.label).join(', ') || 'nobody'}. The text before your changes stays under Versions.` });

export async function explorer(main, me, folders, [id, entry], params, live) {
  if (!id) return start(main, folders, params);
  const folder = folders.find(f => f.folder_id === id);
  if (!folder) return void add(main, h('p', 'That folder is not there any more.'), h('a', { href: '#/explore' }, 'All files'));
  const people = new Map((await loading(all('keys').catch(() => []), main)).map(k => [k.key_id, k]));
  const by = c => c && (people.has(c.key_id) ? person(people.get(c.key_id)) : c.key_label);
  const side = h('aside.card.about'), others = (folder.people ?? []).filter(p => p.role !== 'owner');
  let turn = 0;
  // What is known about one item, or about the directory that is open.
  const about = async (e, load) => {
    const mine = ++turn;
    const base = `folders/${id}`;
    const [now, shares, old] = e ? await loading(Promise.all([
      api('GET', `${base}/entries/${e.entry_id}${query({ totals: e.type === 'dir' })}`).catch(() => null),
      api('GET', `${base}/shares${query({ entry_id: e.entry_id })}`).then(v => v.items, () => []),
      e.type === 'file' ? api('GET', `${base}/entries/${e.entry_id}/versions`).then(v => v.items.length, () => 0) : null,
    ]), () => mine === turn && !side.childElementCount && side) : [folder, [], null];
    if (mine !== turn || !now) return;
    const file = e?.type === 'file', holds = e ? now.totals : folder;
    const shot = file && PICTURE.test(e.name) && e.size < 2e7 && h('img', { alt: '' });
    if (shot) api('POST', `${base}/entries/${e.entry_id}/link`, { inline: true }).then(l => { shot.src = l.path; }, () => {});
    side.replaceChildren(...[
      shot,
      h('h2', e?.name ?? folder.name), h('p', belongs(folder)),
      e && h('div.row.spaced', file && button('Open', () => desk.open(now, [now], load), 'main'), file && canEdit(e) && button('Edit', () => change(now, load, folder)),
        file && button('Versions', () => versions(now, load, true, true, (v, some) => desk.open(v, some, load))), button('What happened', () => history(now))),
      h('table', [
        ['Size', file ? size(now.size) : `${count(holds.files, 'file')}, ${size(holds.size)}`],
        e && ['In', h('span.mono', `${folder.name}${now.path}`)],
        !e && ['On the server', h('span.mono', folder.directory)],
        now.mtime && ['File date', moment(now.mtime)],
        now.changed_at && ['Last change', [moment(now.changed_at), h('div', by(now.changed_by), now.changed_by.device_name !== now.changed_by.key_label && h('span.small.soft', ` ${now.changed_by.device_name}`))]],
        old !== null && ['Older versions', old.toLocaleString()],
      ].filter(Boolean).map(([a, b]) => h('tr', h('th', a), h('td', b)))),
      h('h3', 'Who can open it'),
      h('ul.can', [...owners(folder), ...others].map(p => h('li', person(p), h('span.small.soft', RIGHTS[p.role]))),
        shares.map(s => h('li', person(people.get(s.key_id) ?? s), h('span.small.soft', `${s.role === 'owner' ? 'full control' : RIGHTS[s.role]}, shared one by one`))),
        h('li.small.soft', 'And every admin')),
    ].flat().filter(Boolean));
  };
  const desk = {
    side,
    banner: h('div.note.owner', { class: `note owner ${color(folder)}` }, belongs(folder), others.length > 0 && h('span.small', 'Also used by ', names(others))),
    by: e => by(e.changed_by),
    open: (e, some, load) => preview(e, some, { belongs: () => belongs(folder), saved: load }),
    pick: about,
    loaded: (here, items, load) => about(here, load),
    actions: (e, load) => [act(e, load, folder)],
    tools: (here, items, load) => [button([icon('file'), 'New text file'], () => form('New text file', field('Name', h('input', { name: 'name', required: true, autocomplete: 'off', placeholder: 'notes.txt' })), 'Create', async v => {
      const name = v.name.trim();
      if (items.some(i => i.name.toLowerCase() === name.toLowerCase())) throw new Error('There is already something with that name here.');
      return (await api('PUT', `folders/${id}/files?path=${enc(`${here ? here.path : ''}/${name}`)}`, new Blob([]))).entry;
    }).then(e => { if (e) { load(); change(e, load, folder); } }))],
  };
  // The page treats an admin like an owner here. The server has the last word either way.
  await filesView(main, { ...folder, role: 'owner', admin: true }, entry === 'trash' ? undefined : entry, { trash: entry === 'trash', live, desk });
}

// All folders by the person they belong to, and a search through all of them.
async function start(main, folders, params) {
  const keys = (await all('keys')).filter(k => !k.revoked_at);
  const people = new Map(keys.map(k => [k.key_id, k])), groups = [...new Set(keys.map(k => k.group).filter(Boolean))].sort();
  const pick = (name, list, label) => h('select.auto', { name, 'aria-label': label, onchange: () => update() }, list.map(([v, t]) => h('option', { value: v, selected: v === (params.get(name) ?? '') }, t)));
  const search = h('input', { name: 'q', type: 'search', placeholder: 'Search all files by name', 'aria-label': 'Search all files by name', value: params.get('q') ?? '', oninput: () => { clearTimeout(timer); timer = setTimeout(update, 250); } });
  const who = pick('who', [['', 'Everybody'], ...groups.map(g => [`group:${g}`, `Group: ${g}`]), ...keys.map(k => [k.key_id, k.label]), ['nobody', 'Nobody yet']], 'Whose files');
  const kind = pick('kind', KINDS, 'Kind'), since = pick('since', SINCE, 'Changed'), larger = pick('larger', LARGER, 'Size'), sort = pick('sort', SORTS, 'Order');
  const box = h('div'), inputs = [search, who, kind, since, larger, sort];
  let timer, turn = 0;

  const chosen = () => who.value.startsWith('group:') ? keys.filter(k => `group:${k.group}` === who.value).map(k => k.key_id) : who.value ? [who.value] : null;
  const update = () => {
    const now = query(Object.fromEntries(inputs.map(i => [i.name, i.value.trim()])));
    // Coming back from a folder shows the same search again.
    window.history.replaceState(null, '', `#/explore${now}`);
    const looks = [search, kind, since, larger].some(i => i.value.trim());
    sort.hidden = !looks;
    looks ? results() : byPerson();
  };

  const line = f => h('a.item.plot', { href: `#/explore/${f.folder_id}`, class: `item plot ${color(f)}` }, icon('folder', 'folder'),
    h('span.grow', h('span.name', f.name), h('span.small.soft', f.people?.length > 1 && ['Used by ', count(f.people.length, 'person', 'people')])),
    h('span.dots', (f.people ?? []).filter(p => p.role !== 'owner').slice(0, 6).map(p => h('i', { class: `dot who-${p.color}`, title: `${p.label} ${RIGHTS[p.role]}` }))),
    h('span.count', f.missing ? h('span.bad', 'Disk not there') : count(f.files, 'file')), h('span.size', size(f.size)));
  const byPerson = () => {
    turn++;
    const some = chosen(), parts = [];
    const part = (head, list, cls) => parts.push(h('section', { class: `owned ${cls}` }, h('div.row.owned-head', head, h('span.small.soft', list.length ? `${count(list.length, 'folder')}, ${size(list.reduce((n, f) => n + f.size, 0))}` : 'No folder')), list.length > 0 && h('div.list', list.map(line))));
    for (const k of keys) {
      if (some && !some.includes(k.key_id)) continue;
      const own = folders.filter(f => owners(f).some(p => p.key_id === k.key_id));
      if (own.length || some) part([h('h2', person(k)), k.group && h('span.tag', k.group)], own, `who-${k.color}`);
    }
    const left = folders.filter(f => !owners(f).length);
    if (left.length && (!some || who.value === 'nobody')) part(h('h2', 'Nobody yet'), left, '');
    box.replaceChildren(...(parts.length ? parts : [h('div.empty', icon('folder'), h('div', 'There are no folders here yet.'))]));
  };

  const results = async () => {
    const mine = ++turn, list = h('div.list.found'), status = h('p.soft.small', { role: 'status' }), foot = h('div.more');
    box.replaceChildren(status, list, foot);
    const ask = { q: search.value.trim(), kind: kind.value, sort: sort.value, min_size: larger.value && Number(larger.value), since: since.value && new Date(Date.now() - since.value * 864e5).toISOString() };
    const some = chosen(), items = [];
    const load = async page => {
      const v = await attempt(() => loading(api('GET', `files${query({ ...ask, page })}${(some ?? []).map(o => `&owner=${enc(o)}`).join('')}`.replace(/^files&/, 'files?')), () => mine === turn && box));
      if (mine !== turn || !v) return;
      items.push(...v.items);
      list.append(...v.items.map(row));
      status.textContent = items.length ? `${count(items.length, 'item')}${v.next ? ' so far' : ''}` : 'Nothing like that was found.';
      list.hidden = !items.length;
      foot.replaceChildren(...(v.next ? [button('Show more', () => load(v.next))] : []));
    };
    const again = () => { if (main.isConnected) results(); };
    const row = e => {
      const f = folders.find(f => f.folder_id === e.folder_id) ?? { folder_id: e.folder_id, name: e.folder_name };
      const file = e.type === 'file', place = `#/explore/${e.folder_id}${e.parent_id ? `/${e.parent_id}` : ''}`;
      const open = () => preview(e, items.filter(i => i.type === 'file'), { belongs: x => belongs(folders.find(f => f.folder_id === x.folder_id) ?? {}), saved: again });
      const more = button(icon('more'), () => menu(more, [
        file ? ['Open', open] : ['Open', () => location.assign(`#/explore/${e.folder_id}/${e.entry_id}`)], file && act(e, again, f),
        ['Show in its folder', () => location.assign(place)], ['Download', () => download(e)],
        file && ['Versions', () => versions(e, again, true, true, (v, some) => preview(v, some, { belongs: () => belongs(f) }))], ['What happened', () => history(e)]]), 'plain', { 'aria-label': `Actions for ${e.name}` });
      return h('div.item', { class: `item ${color(f)}` }, icon(file ? 'file' : 'folder', file ? '' : 'folder'),
        h('span.grow', file ? h('button.name.cut', { type: 'button', onclick: open }, e.name) : h('a.name.cut', { href: `#/explore/${e.folder_id}/${e.entry_id}` }, e.name),
          h('a.small.soft.cut.place', { href: place }, `${f.name}${e.path.slice(0, e.path.lastIndexOf('/'))}`)),
        h('span.by', names(owners(f))), h('span.when', ago(e.changed_at), h('div.small.soft.cut', people.has(e.changed_by?.key_id) ? `by ${people.get(e.changed_by.key_id).label}` : e.changed_by && `by ${e.changed_by.key_label}`)),
        h('span.size', file ? size(e.size) : ''), more);
    };
    await load();
  };

  document.title = 'All files – Trove';
  add(main, h('div.head', h('h1.grow', 'All files'), h('p.soft.small', `${count(folders.length, 'folder')}, ${count(folders.reduce((n, f) => n + f.files, 0), 'file')}, ${size(folders.reduce((n, f) => n + f.size, 0))}`)),
    h('div.filters', h('div.search', icon('search'), search), who, kind, since, larger, sort), box);
  update();
}
