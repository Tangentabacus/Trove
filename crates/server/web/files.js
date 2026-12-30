// The file manager.
import { api, all, h, add, icon, button, toast, attempt, dialog, confirm, form, field, menu, query, enc, size, count, moment, ago, date, save } from '/lib.js';
import { upload, gather, chosen } from '/upload.js';
import { share, folderRights } from '/share.js';

const PICTURES = /\.(jpe?g|png|gif|webp|avif|bmp|heic)$/i, FILMS = /\.(mp4|m4v|mov|webm|mkv|ogv)$/i, SOUNDS = /\.(mp3|m4a|aac|ogg|opus|oga|flac|wav)$/i;
const TEXTS = /\.(txt|md|log|csv|tsv|json|xml|ya?ml|toml|ini|conf|cfg|sh|bat|ps1|py|rs|jsx?|tsx?|css|html?|c|h|cpp|java|go|rb|php|sql|srt|vtt|nfo|svg)$/i;
const looks = e => e.type === 'dir' ? 'folder' : PICTURES.test(e.name) ? 'image' : FILMS.test(e.name) ? 'film' : SOUNDS.test(e.name) ? 'music' : 'file';
const canShow = e => PICTURES.test(e.name) || FILMS.test(e.name) || SOUNDS.test(e.name) || TEXTS.test(e.name) || /\.pdf$/i.test(e.name);

const order = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });
const sorts = {
  name: (a, b) => order.compare(a.name, b.name),
  size: (a, b) => (b.size ?? 0) - (a.size ?? 0),
  time: (a, b) => (b.mtime ?? '').localeCompare(a.mtime ?? ''),
};

const link = (e, inline, version) => api('POST', `folders/${e.folder_id}/entries/${e.entry_id}/link`, { inline, version_id: version });
export async function download(e, version) {
  const l = await attempt(() => link(e, false, version));
  if (l) h('a', { href: l.path, download: '' }).click();
}

// Shows a file in the browser's own viewer, with the others of its directory one key away.
async function show(e, siblings, save) {
  await dialog(close => {
    const stage = h('div.stage'), title = h('b.grow.cut');
    let now = e;
    const put = async f => {
      now = f;
      title.textContent = f.name;
      stage.replaceChildren();
      const l = await attempt(() => link(f, true));
      if (!l || now !== f) return;
      const src = l.path;
      stage.replaceChildren(PICTURES.test(f.name) ? h('img', { src, alt: f.name })
        : FILMS.test(f.name) ? h('video', { src, controls: true, autoplay: true, playsinline: true })
          : SOUNDS.test(f.name) ? h('audio', { src, controls: true, autoplay: true })
            : h('iframe', { src, title: f.name }));
    };
    const go = n => {
      const i = siblings.indexOf(now) + n;
      if (siblings[i]) put(siblings[i]);
    };
    put(e);
    return h('div.view.grow', { style: undefined, onkeydown: k => { if (k.key === 'ArrowRight') go(1); if (k.key === 'ArrowLeft') go(-1); } },
      h('header', title, siblings.length > 1 && button('‹', () => go(-1), 'plain', { 'aria-label': 'Previous' }), siblings.length > 1 && button('›', () => go(1), 'plain', { 'aria-label': 'Next' }),
        save && button('Download', () => download(now)), button(icon('close'), () => close(), 'plain', { 'aria-label': 'Close' })), stage);
  }, 'view');
}

// Asks for a directory. Gives its ID, null for the top level, or undefined.
function pick(folder, moving) {
  return dialog(close => {
    const list = h('div.list'), where = h('p.soft');
    let here = null;
    const open = async d => {
      here = d;
      where.textContent = d ? d.path : 'Top level';
      const items = (await attempt(() => all(`folders/${folder.folder_id}/entries${query({ limit: 1000, parent_id: d?.entry_id })}`))) || [];
      list.replaceChildren(...[
        d && h('div.item', h('span'), h('button.name', { type: 'button', onclick: async () => open(d.parent_id ? await api('GET', `folders/${folder.folder_id}/entries/${d.parent_id}`) : null) }, '‹ Back')),
        ...items.filter(i => i.type === 'dir' && !moving.has(i.entry_id)).map(i => h('div.item', icon('folder', 'folder'), h('button.name', { type: 'button', onclick: () => open(i) }, i.name))),
      ].filter(Boolean));
      if (!list.children.length) list.append(h('p.empty.small', 'No directories here.'));
    };
    open(null);
    return [h('h2', `Move ${count(moving.size, 'item')} to`), where, list,
      h('div.actions', button('Cancel', () => close()), button('Move here', () => close({ id: here?.entry_id ?? null }), 'main'))];
  });
}

function versions(e, reload, may, save) {
  return dialog(close => {
    const list = h('div', h('p.soft', 'Loading…'));
    attempt(async () => {
      const { items } = await api('GET', `folders/${e.folder_id}/entries/${e.entry_id}/versions`);
      list.replaceChildren(items.length ? h('table', h('tr', h('th', 'Changed'), h('th', 'By'), h('th', 'Size'), h('th')), items.map(v =>
        h('tr', h('td', moment(v.mtime), h('div.small.soft', `kept until ${date(v.recoverable_until)}`)), h('td', v.key_label, h('div.small.soft', v.device_name)), h('td', size(v.size)),
          h('td', h('div.row', save && button('Download', () => download(e, v.version_id)),
            may && button('Restore', async () => {
              if (await attempt(() => api('POST', `folders/${e.folder_id}/entries/${e.entry_id}/restore`, { version_id: v.version_id }), 'The older version is current again.')) { close(); reload(); }
            })))))) : h('p.soft', 'There are no older versions. Edits made directly on the server’s disk leave none.'));
    });
    return [h('h2', `Older versions of ${e.name}`), list, h('div.actions', button('Close', () => close()))];
  });
}

function history(e) {
  return dialog(close => {
    const list = h('div', h('p.soft', 'Loading…'));
    attempt(async () => {
      const { items } = await api('GET', `events${query({ folder_id: e.folder_id, entry_id: e.entry_id })}`);
      list.replaceChildren(...items.map(v => h('div.event', h('time.small.soft', moment(v.at)), h('p', v.message))), ...(items.length ? [] : [h('p.soft', 'Nothing is recorded.')]));
    });
    return [h('h2', `What happened to ${e.name}`), list, h('div.actions', button('Close', () => close()))];
  });
}

export async function filesView(main, folder, id, { trash = false, live }) {
  const base = `folders/${folder.folder_id}`;
  const may = folder.role === 'editor' || folder.role === 'owner', all = folder.role === 'owner';
  // A single file that somebody shared has nothing beside it. Without `save` there is only the browser's own viewer.
  const single = folder.share && folder.type === 'file', save = folder.download !== false, hands = all || folder.admin;
  const href = d => `#/files/${folder.folder_id}${d ? '/' + d : ''}`;
  let items = [], here = null, find = '', sort = 'name', back = false, turn = 0;
  let shared = new Set();
  const picked = new Set();
  const list = h('div.list', { role: 'table', 'aria-label': 'Files' });
  const status = h('p.soft.small');
  const crumbs = h('nav.crumbs.grow', { 'aria-label': 'Path' });
  const bar = h('div.row');
  const box = h('div', list, status);

  const change = async (f, done) => { if (await attempt(f, done)) load(); };
  const act = {
    open: e => e.type === 'dir' ? location.assign(href(e.entry_id)) : canShow(e) ? show(e, shown().filter(canShow), save) : save ? download(e) : toast('The browser cannot show this kind of file, and downloading is turned off for it.', true),
    rename: e => form('Rename', field('New name', h('input', { name: 'name', value: e.name, required: true, autocomplete: 'off', onfocus: x => x.target.setSelectionRange(0, e.type === 'file' && e.name.lastIndexOf('.') > 0 ? e.name.lastIndexOf('.') : e.name.length) })), 'Rename',
      v => api('PATCH', `${base}/entries/${e.entry_id}`, { name: v.name.trim() })).then(ok => ok && load()),
    async move(some, to) {
      to ??= await pick(folder, new Set(some.map(e => e.entry_id)));
      if (!to) return;
      await change(async () => { for (const e of some) await api('PATCH', `${base}/entries/${e.entry_id}`, { parent_id: to.id }); }, `Moved ${some.length === 1 ? some[0].name : count(some.length, 'item')}.`);
    },
    async remove(some) {
      const what = some.length === 1 ? some[0].name : count(some.length, 'item');
      if (!await confirm(`Delete ${what}?`, ['It is deleted on every computer that syncs this folder.', `It can be brought back from Deleted files for ${count(folder.retention, 'day')}.`], 'Delete')) return;
      await change(async () => { for (const e of some) await api('DELETE', `${base}/entries/${e.entry_id}?recursive=true`); }, `Deleted ${what}.`);
    },
    restore: some => change(async () => {
      let lost = 0;
      for (const e of some) lost += (await api('POST', `${base}/entries/${e.entry_id}/restore`, {})).not_recoverable ?? 0;
      if (lost) toast(`${count(lost, 'file')} could not be brought back, because the content is gone.`, true);
    }, 'Restored.'),
    async purge(some) {
      if (!await confirm('Delete for good?', `${some.length === 1 ? some[0].name : count(some.length, 'item')} and all older versions will be destroyed now. This cannot be undone.`, 'Delete for good')) return;
      await change(async () => { for (const e of some) await api('DELETE', `${base}/entries/${e.entry_id}/trash`); }, 'Deleted for good.');
    },
  };
  const actions = e => trash ? [
    may && ['Restore', () => act.restore([e])],
    folder.role === 'owner' && ['Delete for good', () => act.purge([e]), 'bad'],
  ] : [
    (save || e.type === 'dir' || canShow(e)) && [e.type === 'dir' || canShow(e) ? 'Open' : 'Download', () => act.open(e)],
    save && (e.type === 'dir' ? ['Download as zip', () => download(e)] : canShow(e) && ['Download', () => download(e)]),
    hands && ['Share', () => share(folder, e, load)],
    may && ['Rename', () => act.rename(e)],
    may && !single && ['Move', () => act.move([e])],
    e.type === 'file' && ['Older versions', () => versions(e, load, may, save)],
    !folder.share && ['What happened', () => history(e)],
    may && (!single || all) && ['Delete', () => act.remove([e]), 'bad'],
  ];

  const shown = () => {
    // The server lists deleted things by when they were deleted.
    if (trash) return items;
    return [...items].sort((a, b) => (b.type === 'dir') - (a.type === 'dir') || sorts[sort](a, b) * (back ? -1 : 1));
  };
  const drawBar = () => {
    const some = items.filter(e => picked.has(e.entry_id));
    bar.replaceChildren(...(some.length ? [
      h('b', `${some.length} selected`),
      ...(trash ? [may && button('Restore', () => act.restore(some)), folder.role === 'owner' && button('Delete for good', () => act.purge(some), 'danger')]
        : [may && !single && button('Move', () => act.move(some)), may && (!single || all) && button('Delete', () => act.remove(some), 'danger')]).filter(Boolean),
      button('Clear', () => { picked.clear(); draw(); }, 'plain'),
    ] : trash || !may ? [] : single ? [button([icon('up'), 'Replace with a newer version'], () => replace(), 'main')] : [
      button([icon('up'), 'Upload'], e => menu(e.currentTarget, [['Files', () => choose(false)], ['A whole directory', () => choose(true)]]), 'main'),
      button([icon('plus'), 'New directory'], () => form('New directory', field('Name', h('input', { name: 'name', required: true, autocomplete: 'off' })), 'Create',
        v => api('POST', `${base}/entries`, { path: `${here ? here.path : ''}/${v.name.trim()}` })).then(ok => ok && load())),
    ]));
  };
  const replace = () => {
    const i = h('input', { type: 'file', onchange: () => upload(folder.folder_id, null, [{ path: items[0].name, file: i.files[0], old: items[0] }], load) });
    i.click();
  };
  const choose = whole => {
    const i = h('input', { type: 'file', multiple: true, onchange: () => upload(folder.folder_id, here, chosen(i.files), load) });
    if (whole) i.webkitdirectory = true;
    i.click();
  };

  const line = e => {
    const more = button(icon('more'), x => { x.stopPropagation(); menu(more, actions(e)); }, 'plain', { 'aria-label': `Actions for ${e.name}` });
    const tick = h('input', { type: 'checkbox', checked: picked.has(e.entry_id), 'aria-label': `Select ${e.name}`, onchange: x => { x.target.checked ? picked.add(e.entry_id) : picked.delete(e.entry_id); drawBar(); } });
    const name = trash ? h('span.name.cut', e.path) : h(e.type === 'dir' ? 'a.name.cut' : 'button.name.cut', e.type === 'dir' ? { href: href(e.entry_id) } : { type: 'button', onclick: () => act.open(e) }, find ? e.path : e.name);
    const mark = shared.has(e.entry_id) && !trash && button(icon('people'), () => share(folder, e, load), 'plain', { title: 'Shared', 'aria-label': `Shared: ${e.name}` });
    const row = h('div.item', {
      role: 'row', draggable: may && !trash,
      oncontextmenu: x => { if (getSelection().isCollapsed) { x.preventDefault(); menu(more, actions(e)); } },
      ondragstart: x => { x.dataTransfer.setData('trove/entries', JSON.stringify([...(picked.has(e.entry_id) ? picked : [e.entry_id])])); x.dataTransfer.effectAllowed = 'move'; },
    }, may ? tick : icon(looks(e), looks(e)), h('span.row.grow', may && icon(looks(e), looks(e)), h('span.grow', name), mark), h('span.size', e.type === 'file' ? size(e.size) : ''),
    h('span.when', trash ? `until ${date(e.recoverable_until)}` : e.mtime ? ago(e.mtime) : ''), more);
    if (e.type === 'dir' && !trash && may) target(row, { id: e.entry_id });
    return row;
  };
  // Lets things be dropped on a directory to move them there.
  const target = (el, to) => {
    const ours = x => x.dataTransfer.types.includes('trove/entries');
    el.addEventListener('dragover', x => { if (ours(x)) { x.preventDefault(); el.classList.add('over'); } });
    el.addEventListener('dragleave', () => el.classList.remove('over'));
    el.addEventListener('drop', x => {
      el.classList.remove('over');
      if (!ours(x)) return;
      x.preventDefault();
      const ids = new Set(JSON.parse(x.dataTransfer.getData('trove/entries')));
      ids.delete(to.id);
      act.move(items.filter(e => ids.has(e.entry_id)), to);
    });
  };
  const draw = () => {
    drawBar();
    const by = (what, text, cls) => h(`button.${cls || 'grow'}`, { type: 'button', onclick: () => { back = sort === what && !back; sort = what; draw(); }, 'aria-label': `Sort by ${text}` }, text, sort === what ? (back ? ' ↑' : ' ↓') : '');
    const rows = shown().map(line);
    list.replaceChildren(...(rows.length ? [
      !trash && h('div.item.titles', { role: 'row' }, h('span'), by('name', 'Name'), by('size', 'Size', 'size'), by('time', 'Changed', 'when'), h('span')), ...rows,
    ].filter(Boolean) : [h('div.empty', icon(trash ? 'trash' : 'folder'), h('div', find ? 'Nothing has that in its name.' : trash ? 'Nothing was deleted lately.' : may ? 'Drop files here, or press Upload.' : 'Nothing is here yet.'))]));
    status.textContent = items.length ? `${count(items.length, 'item')}${find ? ' found' : ''}` : '';
  };

  async function load() {
    const mine = ++turn;
    const q = { limit: 1000, parent_id: id, deleted: trash, q: find, recursive: !!find };
    let page, fresh = [];
    do {
      const v = await attempt(() => api('GET', `${base}/entries${query({ ...q, page })}`));
      if (mine !== turn) return;
      if (!v) return;
      if (v.parent !== undefined || !id) { here = v.parent ?? null; }
      fresh.push(...v.items);
      page = v.next;
      // The first thousand are on screen while the others arrive.
      if (page && fresh.length === v.items.length && !items.length) { items = fresh.slice(); drawCrumbs(); draw(); }
    } while (page && fresh.length < 100000);
    if (hands && !trash) shared = new Set((await api('GET', `${base}/shares`).catch(() => ({ items: [] }))).items.map(i => i.entry_id));
    if (mine !== turn) return;
    items = fresh;
    for (const p of [...picked]) if (!items.some(e => e.entry_id === p)) picked.delete(p);
    await drawCrumbs();
    draw();
  }
  async function drawCrumbs() {
    if (trash) { crumbs.replaceChildren(h('h1', 'Deleted files')); return; }
    const up = [];
    for (let e = here; e?.parent_id;) {
      e = await api('GET', `${base}/entries/${e.parent_id}`).catch(() => null);
      if (e) up.unshift(e);
    }
    const step = (text, to) => { const a = h('a', { href: href(to) }, text); if (may) target(a, { id: to ?? null }); return a; };
    crumbs.replaceChildren(...(here ? [step(folder.name), h('span.soft', '/'), ...up.flatMap(e => [step(e.name, e.entry_id), h('span.soft', '/')]), h('h1.cut', here.name)] : [h('h1.cut', folder.name)]));
    document.title = `${here?.name ?? folder.name} – Trove`;
  }

  if (may && !trash && !single) {
    const files = x => x.dataTransfer.types.includes('Files');
    let deep = 0;
    main.ondragenter = x => { if (files(x)) { deep++; box.classList.add('dropping'); } };
    main.ondragleave = x => { if (files(x) && --deep <= 0) { deep = 0; box.classList.remove('dropping'); } };
    main.ondragover = x => { if (files(x)) x.preventDefault(); };
    main.ondrop = async x => {
      if (!files(x)) return;
      x.preventDefault();
      deep = 0;
      box.classList.remove('dropping');
      const some = await attempt(() => gather(x.dataTransfer));
      if (some) upload(folder.folder_id, here, some, load);
    };
  }
  let timer;
  const search = h('input', { type: 'search', placeholder: 'Search names', 'aria-label': 'Search names', oninput: () => { clearTimeout(timer); timer = setTimeout(() => { find = search.value.trim(); items = []; load(); }, 250); } });
  const reading = h('div.note', { hidden: true }, h('p', 'Trove is still reading this folder. Files appear as they are read.'));
  add(main, h('div.head', crumbs, h('div.search', icon('search'), search)),
    folder.missing && h('div.note.bad', h('p', `The disk of this folder is not there at the moment (${folder.directory}). Nothing is lost: it goes on by itself when the disk is back.`)),
    reading,
    folder.share && !trash && h('p.small.soft', `${folder.shared_by} shared this with you.${save ? '' : ' Downloading is turned off.'}`),
    !folder.role && h('div.note.row.between', h('p', 'You can look here because you run this server. The activity log shows what you open.'),
      button('Let me change files', () => attempt(() => api('PUT', `${base}/access/${folder.me}`, { role: 'editor' }), 'You can change files here now.').then(ok => ok && live.reload()))),
    h('div.head', bar, h('span.grow'), !trash && hands && !single && (here || !folder.share || folder.entry_id) && button([icon('people'), 'Share'], () => here ? share(folder, here, load) : folder.share ? share(folder, folder, load) : details(folder, live.reload), 'plain'),
      !trash && !folder.share && button('Folder details', () => details(folder, live.reload), 'plain')), box);
  live.head = f => { if (f === folder.folder_id) { clearTimeout(timer); timer = setTimeout(load, 300); } };
  await load();
  while (main.isConnected && !folder.share) {
    const now = await api('GET', base).catch(() => null);
    reading.hidden = !now?.indexing;
    if (!now?.indexing) break;
    await new Promise(r => setTimeout(r, 2000));
  }
}

async function details(folder, reload) {
  const base = `folders/${folder.folder_id}`;
  const f = await attempt(() => api('GET', base));
  if (!f) return;
  const owner = f.role === 'owner' || folder.admin;
  await dialog(close => {
    const who = owner && h('div', h('h2', 'Who can use it'), folderRights(f));
    const facts = [
      ['Files', `${count(f.files, 'file')}, ${size(f.size)}`], ['Older versions', size(f.old_versions_size)], ['On the server', h('span.mono', f.directory)],
      ['Changes on the disk', f.file_events === null ? 'Checking…' : f.file_events ? 'Noticed at once' : 'Noticed within 10 minutes'],
    ];
    return [h('h2', f.name), h('table', facts.map(([a, b]) => h('tr', h('th', a), h('td', b)))),
      f.health.damaged_files > 0 && h('div.note.bad', `${count(f.health.damaged_files, 'file')} on the server’s disk ${f.health.damaged_files === 1 ? 'is' : 'are'} damaged. They are repaired as soon as a computer with a good copy connects.`),
      f.server_issues.length > 0 && h('details', h('summary', `${count(f.server_issues.length, 'item')} on the server cannot sync`), h('table', f.server_issues.map(i => h('tr', h('td.mono', i.path), h('td.small', i.detail))))),
      who,
      h('div.actions', owner && button('Rename', () => form('Rename the folder', field('Name', h('input', { name: 'name', value: f.name, required: true }), 'The directory on the disk keeps its name.'), 'Rename', v => api('PATCH', base, v)).then(ok => { if (ok) { close(); reload(); } })),
        owner && button('Stop syncing', async () => {
          if (await confirm(`Stop syncing ${f.name}?`, ['All files stay where they are, on the server and on every computer.', 'Older versions and deleted files go after their usual time.'], 'Stop syncing')
            && await attempt(() => api('DELETE', base), `${f.name} is not synced any more.`)) { close(); location.hash = '#/'; reload(); }
        }, 'danger'), button('Close', () => close(), 'main'))];
  });
}

export async function addFolder(me, done) {
  const admin = me.scopes.includes('admin');
  const dirs = admin ? (await attempt(() => api('GET', 'library')))?.items ?? [] : [];
  const made = await form('Add a folder', [
    field('Name', h('input', { name: 'name', autocomplete: 'off', placeholder: 'Family' })),
    dirs.length > 0 && field('Use what is already on the server', h('select', { name: 'directory' }, h('option', { value: '' }, 'No, start with an empty folder'),
      dirs.map(d => h('option', { value: d.directory }, `${d.name} (${d.items >= 1000 ? '1,000 or more' : d.items} items)`))), 'Nothing in it is copied or moved. Other programs can go on using it.'),
  ], 'Add', v => {
    const d = dirs.find(d => d.directory === v.directory);
    return api('POST', 'folders', { name: v.name.trim() || d?.name || '', ...(d && { directory: d.directory }) });
  });
  if (made?.folder_id) { await done(); location.hash = `#/files/${made.folder_id}`; }
}
