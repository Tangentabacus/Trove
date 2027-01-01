// The file manager.
import { api, all, h, add, icon, button, toast, attempt, dialog, confirm, form, field, menu, query, words, size, count, moment, ago, date, save, moreShares, loading } from '/lib.js';
import { upload, gather, chosen } from '/upload.js';
import { share, folderRights } from '/share.js';
import { rewind, holds, question } from '/rewind.js';

const PICTURES = /\.(jpe?g|png|gif|webp|avif|bmp|heic)$/i, FILMS = /\.(mp4|m4v|mov|webm|mkv|ogv)$/i, SOUNDS = /\.(mp3|m4a|aac|ogg|opus|oga|flac|wav)$/i;
const TEXTS = /\.(txt|md|log|csv|tsv|json|xml|ya?ml|toml|ini|conf|cfg|sh|bat|ps1|py|rs|jsx?|tsx?|css|html?|c|h|cpp|java|go|rb|php|sql|srt|vtt|nfo|svg)$/i;
const looks = e => e.type === 'dir' ? 'folder' : PICTURES.test(e.name) ? 'image' : FILMS.test(e.name) ? 'film' : SOUNDS.test(e.name) ? 'music' : 'file';
const canShow = e => PICTURES.test(e.name) || FILMS.test(e.name) || SOUNDS.test(e.name) || TEXTS.test(e.name) || /\.pdf$/i.test(e.name);
const called = some => some.length === 1 ? some[0].name : count(some.length, 'item');

const order = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });
const sorts = {
  name: (a, b) => order.compare(a.name, b.name),
  size: (a, b) => (b.size ?? 0) - (a.size ?? 0),
  time: (a, b) => (b.mtime ?? '').localeCompare(a.mtime ?? ''),
};

// Of an old version if that is what `e` is.
export const link = (e, inline) => api('POST', `folders/${e.folder_id}/entries/${e.entry_id}/link`, { inline, version_id: e.version_id });
export async function download(e) {
  const l = await attempt(() => link(e, false));
  if (l) h('a', { href: l.path, download: '' }).click();
}
// Several things come as one zip.
async function downloadAll(some) {
  if (some.length === 1) return download(some[0]);
  const [first, ...rest] = some;
  const l = await attempt(() => api('POST', `folders/${first.folder_id}/entries/${first.entry_id}/link`, { also: rest.map(e => e.entry_id) }));
  if (l) h('a', { href: l.path, download: '' }).click();
}

// What is in a directory that is chosen too goes with it. A search can find both.
function tops(some) {
  const dirs = new Set(some.filter(e => e.type === 'dir').map(e => e.path));
  return some.filter(e => {
    for (let i = e.path.lastIndexOf('/'); i > 0; i = e.path.lastIndexOf('/', i - 1)) if (dirs.has(e.path.slice(0, i))) return false;
    return true;
  });
}

// Does one thing after the other, a few at a time. One that fails does not hold up the others.
async function each(some, doing, done, f) {
  let next = 0, good = 0, stop = null;
  const problems = [];
  const bar = h('progress', { max: some.length, value: 0 });
  const box = h('div.toast', h('div.row', h('b.grow.cut', `${doing} ${called(some)}`), button('Stop', () => { stop ??= 'asked'; }, 'plain')), bar);
  const slow = setTimeout(() => document.getElementById('toasts').append(box), 700);
  await Promise.all(Array.from({ length: 4 }, async () => {
    while (next < some.length && !stop) {
      const e = some[next++];
      try {
        await f(e);
        good++;
      } catch (x) {
        // Without a connection or a valid key, the others would fail the same way.
        if (!x.status || x.status === 401) stop = x;
        else problems.push(`${e.name}: ${words(x)}`);
      }
      bar.value++;
    }
  }));
  clearTimeout(slow);
  box.remove();
  const ok = good === some.length ? `${done} ${called(some)}.` : `${done} ${good.toLocaleString()} of ${count(some.length, 'item')}.`;
  if (stop && stop !== 'asked') toast(`${ok} ${words(stop)}`, true);
  else if (problems.length) toast(h('div', h('b', ok), problems.slice(0, 5).map(p => h('div.small', p)), problems.length > 5 && h('div.small', `And ${count(problems.length - 5, 'other')}.`)), true);
  else toast(ok);
}

// Shows a file in the browser's own viewer, with the others of its directory one key away.
async function show(e, siblings, save) {
  await dialog(close => {
    const stage = h('div.stage'), title = h('b.grow.cut');
    let now = e;
    const put = async f => {
      now = f;
      title.textContent = f.about ? `${f.name} – ${f.about}` : f.name;
      stage.replaceChildren();
      const cannot = why => stage.replaceChildren(h('div.cannot', h('p', why), save && button('Download', () => download(f), 'main')));
      if (TEXTS.test(f.name) && f.size > 2e7) return cannot('This file is too large to show here.');
      const here = () => now === f && stage;
      const l = await attempt(() => loading(link(f, true), here));
      if (!l || now !== f) return;
      const src = l.path, onerror = () => now === f && cannot('This browser cannot show this file.');
      stage.replaceChildren(PICTURES.test(f.name) ? h('img', { src, alt: f.name, onerror })
        : FILMS.test(f.name) ? h('video', { src, controls: true, autoplay: true, playsinline: true, onerror })
          : SOUNDS.test(f.name) ? h('audio', { src, controls: true, autoplay: true, onerror })
            : h('iframe', { src, title: f.name }));
      // Films and sounds have a sign of their own in the browser's player.
      const pic = stage.querySelector('img');
      if (pic) loading(new Promise(done => ['load', 'error'].forEach(k => pic.addEventListener(k, done))), here);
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

// Asks for a directory, starting at `from`. Gives its ID, null for the top level, or undefined.
function pick(folder, some, from) {
  const moving = new Set(some.map(e => e.entry_id));
  return dialog(close => {
    const list = h('div.list'), where = h('p.soft');
    const go = button('Move here', () => close({ id: here?.entry_id ?? null }), 'main');
    let here = null;
    const open = async d => {
      here = d;
      // Moving things to where they are does nothing.
      go.disabled = some.every(e => (e.parent_id ?? null) === (d?.entry_id ?? null));
      where.textContent = d ? d.path : `${folder.name}, at the top`;
      const items = (await attempt(() => loading(all(`folders/${folder.folder_id}/entries${query({ limit: 1000, parent_id: d?.entry_id })}`), () => {
        if (here !== d) return;
        list.replaceChildren();
        return list;
      }))) || [];
      if (here !== d) return;
      list.replaceChildren(...[
        d && h('div.item', h('span'), h('button.name', { type: 'button', onclick: async () => open(d.parent_id ? await api('GET', `folders/${folder.folder_id}/entries/${d.parent_id}`) : null) }, '‹ Back')),
        ...items.filter(i => i.type === 'dir' && !moving.has(i.entry_id)).map(i => h('div.item', icon('folder', 'folder'), h('button.name', { type: 'button', onclick: () => open(i) }, i.name))),
      ].filter(Boolean));
      if (!list.children.length) list.append(h('p.empty.small', 'No folders in here.'));
    };
    open(from);
    return [h('h2', `Move ${count(moving.size, 'item')} to`), where, list,
      h('div.actions', button([icon('plus'), 'New folder'], async () => { const d = await makeDir(folder, here); if (d) open(d); }), h('span.grow'),
        button('Cancel', () => close()), go)];
  });
}

// Asks for a name and makes a directory in `parent`, or at the top level.
const makeDir = (folder, parent) => form('New folder', field('Name', h('input', { name: 'name', required: true, autocomplete: 'off' })), 'Create',
  v => api('POST', `folders/${folder.folder_id}/entries`, { path: `${parent ? parent.path : ''}/${v.name.trim()}` }));

// Every version of a file that is still there, to look at, download or bring back.
export function versions(e, reload, may, save, view = show) {
  const base = `folders/${e.folder_id}/entries/${e.entry_id}`;
  return dialog(close => {
    const list = h('div');
    const load = async () => {
      const { current, items } = await api('GET', `${base}/versions`);
      const all = [current, ...items].filter(Boolean).map(v => ({ ...e, ...v, about: `Version ${v.number}, ${moment(v.saved_at)}` }));
      const back = v => attempt(async () => {
        await api('POST', `${base}/restore`, { version_id: v.version_id });
        toast(current ? `Version ${v.number} is current again. What you had is still here, as version ${current.number}.` : `Version ${v.number} is current again.`);
        reload();
        await load();
      });
      list.replaceChildren(...all.map(v => h('div.version',
        h('div.grow', h('div.row', h('b', `Version ${v.number}`), !v.version_id && h('span.tag.good', 'Current'), h('span', moment(v.saved_at))),
          h('div.small.soft', [size(v.size), `${v.key_label}, ${v.device_name}`, v.restored_from && `brought back from version ${v.restored_from}`,
            v.recoverable_until && `kept until ${date(v.recoverable_until)}`].filter(Boolean).join(' · '))),
        h('div.row', (view !== show || canShow(e)) && button('Open', () => view(v, [...all].reverse(), save)), save && button('Download', () => download(v)),
          may && v.version_id && (v.content_hash === current?.content_hash ? h('span.small.soft', 'Same as now') : button('Restore', async x => { const b = x.currentTarget; b.disabled = true; await back(v); b.disabled = false; }, 'main'))))));
      if (!items.length) list.append(h('p.soft.spaced', 'There are no older versions yet. Trove keeps one whenever the file is saved with changes.'));
    };
    attempt(() => loading(load(), list));
    return [h('h2', `Versions of ${e.name}`), list,
      h('details.spaced.small', h('summary', 'Which versions are kept?'),
        h('p', 'Every save for a day, then the last one of every hour for a week, and of every day after that. Fewer if the server’s disk is nearly full. Numbers skip where versions were left out.'),
        h('p', 'A program that changes the file directly on the server’s disk leaves no older version.')),
      h('div.actions', button('Close', () => close()))];
  }, 'box.broad');
}

export function history(e) {
  return dialog(close => {
    const list = h('div');
    attempt(async () => {
      const { items } = await loading(api('GET', `events${query({ folder_id: e.folder_id, entry_id: e.entry_id })}`), list);
      list.replaceChildren(...items.map(v => h('div.event', h('time.small.soft', moment(v.at)), h('p', v.message))), ...(items.length ? [] : [h('p.soft', 'Nothing is recorded.')]));
    });
    return [h('h2', `What happened to ${e.name}`), list, h('div.actions', button('Close', () => close()))];
  });
}

// `desk` is what an admin's explorer adds: another address, one more column, a preview of its own and a panel at the side.
export async function filesView(main, folder, id, { trash = false, live, desk }) {
  const base = `folders/${folder.folder_id}`;
  const may = folder.role === 'editor' || folder.role === 'owner', all = folder.role === 'owner';
  // A single file that somebody shared has nothing beside it. Without `save` there is only the browser's own viewer.
  const single = folder.share && folder.type === 'file', save = folder.download !== false, hands = all || folder.admin;
  const href = d => `#/${desk ? 'explore' : 'files'}/${folder.folder_id}${d ? '/' + d : ''}`;
  const view = desk ? e => desk.open(e, shown().filter(x => x.type === 'file'), load) : (e, some) => show(e, some ?? shown().filter(canShow), save);
  const opens = e => desk || canShow(e);
  // In the trash, only those who can bring things back have a use for choosing them.
  const ticks = may || !trash;
  let items = [], here = null, find = '', sort = 'name', back = false, turn = 0, busy = false, drawn = false;
  const picked = new Set(), rows = new Map();
  let last = null, shared = new Set();
  const list = h('div.list', { role: 'table', 'aria-label': 'Files' });
  const status = h('p.soft.small');
  const crumbs = h('nav.crumbs.grow', { 'aria-label': 'Path' });
  const bar = h('div.row.grow');
  const box = h('div', list, status);

  // Hints that something changed would reload the list after every single one.
  const change = async (...what) => {
    busy = true;
    await each(...what);
    busy = false;
    load();
  };
  const act = {
    open: e => e.type === 'dir' ? location.assign(href(e.entry_id)) : opens(e) ? view(e) : save ? download(e) : toast('The browser cannot show this kind of file, and downloading is turned off for it.', true),
    rename: e => form('Rename', field('New name', h('input', { name: 'name', value: e.name, required: true, autocomplete: 'off', onfocus: x => x.target.setSelectionRange(0, e.type === 'file' && e.name.lastIndexOf('.') > 0 ? e.name.lastIndexOf('.') : e.name.length) })), 'Rename',
      v => api('PATCH', `${base}/entries/${e.entry_id}`, { name: v.name.trim() })).then(ok => ok && load()),
    async move(some, to) {
      some = tops(some);
      to ??= await pick(folder, some, here);
      if (!to) return;
      await change(some, 'Moving', 'Moved', e => api('PATCH', `${base}/entries/${e.entry_id}`, { parent_id: to.id }));
    },
    async remove(some) {
      some = tops(some);
      if (!await confirm(`Delete ${called(some)}?`, ['It is deleted on every computer that syncs this folder.', `It can be brought back from Deleted files for ${count(folder.retention, 'day')}.`], 'Delete')) return;
      await change(some, 'Deleting', 'Deleted', e => api('DELETE', `${base}/entries/${e.entry_id}?recursive=true`));
    },
    async restore(some) {
      let lost = 0;
      await change(some, 'Restoring', 'Restored', async e => { lost += (await api('POST', `${base}/entries/${e.entry_id}/restore`, {})).not_recoverable ?? 0; });
      if (lost) toast(`${count(lost, 'file')} could not be brought back, because the content is gone.`, true);
    },
    async purge(some) {
      if (!await confirm('Delete for good?', `${called(some)} and all older versions will be destroyed now. This cannot be undone.`, 'Delete for good')) return;
      await change(some, 'Deleting', 'Deleted for good:', e => api('DELETE', `${base}/entries/${e.entry_id}/trash`));
    },
  };
  const actions = e => trash ? [
    may && ['Restore', () => act.restore([e])],
    folder.role === 'owner' && ['Delete for good', () => act.purge([e]), 'bad'],
  ] : [
    (save || e.type === 'dir' || opens(e)) && [e.type === 'dir' || opens(e) ? 'Open' : 'Download', () => act.open(e)],
    save && (e.type === 'dir' ? ['Download as zip', () => download(e)] : opens(e) && ['Download', () => download(e)]),
    ...(desk?.actions(e, load) ?? []),
    hands && ['Share', () => share(folder, e, load)],
    may && ['Rename', () => act.rename(e)],
    may && !single && ['Move', () => act.move([e])],
    may && !folder.share && e.type === 'dir' && ['Restore to a date', () => rewind(folder, e, load)],
    e.type === 'file' && ['Versions', () => versions(e, load, may, save, desk && ((v, some) => desk.open(v, some, load)))],
    !folder.share && ['What happened', () => history(e)],
    may && (!single || all) && ['Delete', () => act.remove([e]), 'bad'],
  ];
  // The same for several at once.
  const actionsFor = some => trash ? [
    may && ['Restore', () => act.restore(some)],
    folder.role === 'owner' && ['Delete for good', () => act.purge(some), 'bad'],
  ] : [
    save && ['Download', () => downloadAll(tops(some))],
    may && !single && ['Move', () => act.move(some)],
    may && (!single || all) && ['Delete', () => act.remove(some), 'bad'],
  ];
  const chosenOnes = () => items.filter(e => picked.has(e.entry_id));

  const shown = () => {
    // The server lists deleted things by when they were deleted.
    if (trash) return items;
    return [...items].sort((a, b) => (b.type === 'dir') - (a.type === 'dir') || sorts[sort](a, b) * (back ? -1 : 1));
  };
  const drawBar = () => {
    const some = chosenOnes();
    head.classList.toggle('choosing', some.length > 0);
    bar.replaceChildren(...(some.length ? [
      h('b', `${some.length} selected`),
      ...actionsFor(some).filter(Boolean).map(([text, f, cls]) => button(text, f, cls && 'danger')),
      button('Clear', () => choose([]), 'plain'),
    ] : trash || !may ? [] : single ? [button([icon('up'), 'Replace with a newer version'], () => replace(), 'main')] : [
      button([icon('up'), 'Upload'], e => menu(e.currentTarget, [['Files', () => browse(false)], ['A whole folder', () => browse(true)]]), 'main'),
      button([icon('plus'), 'New folder'], () => makeDir(folder, here).then(ok => ok && load())),
      ...(desk?.tools(here, items, load) ?? []),
    ]));
  };
  // Shows which rows are chosen, without drawing them again.
  const mark = () => {
    for (const [id, { row, tick }] of rows) {
      tick.checked = picked.has(id);
      row.classList.toggle('chosen', tick.checked);
    }
    every.checked = items.length > 0 && picked.size === items.length;
    every.indeterminate = picked.size > 0 && !every.checked;
    drawBar();
  };
  const choose = some => {
    picked.clear();
    some.forEach(e => picked.add(e.entry_id));
    last = null;
    mark();
  };
  const every = h('input', { type: 'checkbox', 'aria-label': 'Select all', title: 'Select all', onchange: () => choose(every.checked ? items : []) });
  // With Shift, everything from the last one that was clicked to this one.
  const toggle = (e, on, range) => {
    const now = shown(), from = range ? now.findIndex(x => x.entry_id === last) : -1, to = now.indexOf(e);
    for (const x of from < 0 ? [e] : now.slice(Math.min(from, to), Math.max(from, to) + 1)) on ? picked.add(x.entry_id) : picked.delete(x.entry_id);
    last = e.entry_id;
    mark();
  };
  const replace = () => {
    const i = h('input', { type: 'file', onchange: () => upload(folder.folder_id, null, [{ path: items[0].name, file: i.files[0], old: items[0] }], load) });
    i.click();
  };
  const browse = whole => {
    const i = h('input', { type: 'file', multiple: true, onchange: () => upload(folder.folder_id, here, chosen(i.files), load) });
    if (whole) i.webkitdirectory = true;
    i.click();
  };

  const line = e => {
    const more = button(icon('more'), x => { x.stopPropagation(); menu(more, actions(e)); }, 'plain', { 'aria-label': `Actions for ${e.name}` });
    const tick = h('input', { type: 'checkbox', checked: picked.has(e.entry_id), 'aria-label': `Select ${e.name}`, onclick: x => toggle(e, x.target.checked, x.shiftKey) });
    const name = trash ? h('span.name.cut', e.path) : h(e.type === 'dir' ? 'a.name.cut' : 'button.name.cut', e.type === 'dir' ? { href: href(e.entry_id) } : { type: 'button', onclick: () => act.open(e) }, find ? e.path : e.name);
    const sign = shared.has(e.entry_id) && !trash && button(icon('people'), () => share(folder, e, load), 'plain', { title: 'Shared', 'aria-label': `Shared: ${e.name}` });
    const row = h('div.item', {
      role: 'row', draggable: may && !trash,
      oncontextmenu: x => { if (getSelection().isCollapsed) { x.preventDefault(); menu(more, picked.size > 1 && picked.has(e.entry_id) ? actionsFor(chosenOnes()) : actions(e)); } },
      ondragstart: x => { x.dataTransfer.setData('trove/entries', JSON.stringify([...(picked.has(e.entry_id) ? picked : [e.entry_id])])); x.dataTransfer.effectAllowed = 'move'; },
    }, ticks ? tick : icon(looks(e), looks(e)), h('span.row.grow', ticks && icon(looks(e), looks(e)), h('span.grow', name), sign), desk && !trash && h('span.by', desk.by(e)), h('span.size', e.type === 'file' ? size(e.size) : ''),
    h('span.when', trash ? `until ${date(e.recoverable_until)}` : e.mtime ? ago(e.mtime) : ''), more);
    if (desk && !trash) row.addEventListener('click', x => { if (!x.target.closest('a, button, input')) desk.pick(e, load); });
    if (ticks) rows.set(e.entry_id, { row, tick });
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
    drawn = true;
    rows.clear();
    const by = (what, text, cls) => h(`button.${cls || 'grow'}`, { type: 'button', onclick: () => { back = sort === what && !back; sort = what; draw(); }, 'aria-label': `Sort by ${text}` }, text, sort === what ? (back ? ' ↑' : ' ↓') : '');
    const lines = shown().map(line);
    list.replaceChildren(...(lines.length ? [
      trash ? ticks && h('div.item.titles', { role: 'row' }, every, h('span', 'Name'), h('span'), h('span.when', 'Kept'), h('span'))
        : h('div.item.titles', { role: 'row' }, every, by('name', 'Name'), desk && h('span.by', 'Changed by'), by('size', 'Size', 'size'), by('time', 'Changed', 'when'), h('span')), ...lines,
    ].filter(Boolean) : [h('div.empty', icon(trash ? 'trash' : 'folder'), h('div', find ? 'Nothing has that in its name.' : trash ? 'Nothing was deleted lately.' : may ? 'Drop files here, or press Upload.' : 'Nothing is here yet.'))]));
    status.textContent = items.length ? `${count(items.length, 'item')}${find ? ' found' : ''}` : '';
    mark();
  };

  // Quietly, if what is on screen is only brought up to date.
  const load = () => drawn ? read() : loading(read(), () => {
    if (drawn) return;
    list.replaceChildren();
    return list;
  });
  async function read() {
    const mine = ++turn;
    const q = { limit: 1000, parent_id: id, deleted: trash, q: find, recursive: !!find, changes: !!desk };
    let page, fresh = [];
    do {
      const v = await attempt(() => api('GET', `${base}/entries${query({ ...q, page })}`));
      if (mine !== turn || !main.isConnected) return;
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
    if (!trash) desk?.loaded(here, items, load);
  }
  async function drawCrumbs() {
    if (trash) { crumbs.replaceChildren(...[desk && h('a', { href: href() }, folder.name), desk && h('span.soft', '/'), h('h1', 'Deleted files')].filter(Boolean)); return; }
    const up = [];
    for (let e = here; e?.parent_id;) {
      e = await api('GET', `${base}/entries/${e.parent_id}`).catch(() => null);
      if (e) up.unshift(e);
    }
    const step = (text, to) => { const a = h('a', { href: href(to) }, text); if (may) target(a, { id: to ?? null }); return a; };
    crumbs.replaceChildren(...(desk ? [h('a', { href: '#/explore' }, 'All files'), h('span.soft', '/')] : []), ...(here ? [step(folder.name), h('span.soft', '/'), ...up.flatMap(e => [step(e.name, e.entry_id), h('span.soft', '/')]), h('h1.cut', here.name)] : [h('h1.cut', folder.name)]));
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
  // The keys that file managers have, unless something else is being typed in or is open.
  const keys = x => {
    if (!main.isConnected) return removeEventListener('keydown', keys);
    if (!ticks || x.defaultPrevented || x.altKey || document.querySelector('dialog, .menu') || x.target.matches('input:not([type=checkbox]), select, textarea')) return;
    const some = chosenOnes();
    if ((x.ctrlKey || x.metaKey) && x.key.toLowerCase() === 'a') choose(items);
    else if (x.key === 'Escape' && some.length) choose([]);
    else if (x.key === 'Delete' && some.length && may && !trash && (!single || all)) act.remove(some);
    else if (x.key === 'F2' && some.length === 1 && may && !trash) act.rename(some[0]);
    else return;
    x.preventDefault();
  };
  addEventListener('keydown', keys);
  const head = h('div.head', bar,
    !trash && hands && !single && (here || !folder.share || folder.entry_id) && button([icon('people'), 'Share'], () => here ? share(folder, here, load) : folder.share ? share(folder, folder, load) : details(folder, live.reload), 'plain'),
    !trash && !folder.share && may && button('Restore to a date', () => rewind(folder, here, load), 'plain'),
    desk && !trash && h('a.button.plain', { href: href('trash') }, icon('trash'), 'Deleted files'),
    !trash && !folder.share && button('Folder details', () => details(folder, live.reload), 'plain'));
  const search = h('input', { type: 'search', placeholder: 'Search names', 'aria-label': 'Search names', oninput: () => { clearTimeout(timer); timer = setTimeout(() => { find = search.value.trim(); items = []; drawn = false; load(); }, 250); } });
  const held = h('div', { role: 'status' });
  const reading = h('div.note', { hidden: true }, h('p', 'Trove is still reading this folder. Files appear as they are read.'));
  add(main, h('div.head', crumbs, h('div.search', icon('search'), search)),
    desk?.banner,
    folder.missing && h('div.note.bad', h('p', `The disk of this folder is not there at the moment (${folder.directory}). Nothing is lost: it goes on by itself when the disk is back.`)),
    reading,
    folder.share && !trash && h('p.small.soft', `${folder.shared_by} shared this with you.${save ? '' : ' Downloading is turned off.'}`),
    held, head, desk && !trash ? h('div.desk', box, desk.side) : box);
  live.held = some => held.replaceChildren(...some.filter(q => q.folder_id === folder.folder_id).map(q => question(q, () => { load(); live.check(); })));
  if (!folder.share) holds().then(some => { live.held?.(some); if (some.length) live.check(); });
  live.head = f => { if (f === folder.folder_id && !busy) { clearTimeout(timer); timer = setTimeout(load, 300); } };
  // The top of a folder has its name at once.
  if (!id) drawCrumbs();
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
  const f = await attempt(() => loading(api('GET', base)));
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

// Several at once: directories that the server has already, and new empty ones. One that fails does not hold up the others.
export async function addFolder(me, done) {
  const admin = me.scopes.includes('admin');
  const library = admin ? await attempt(() => loading(api('GET', 'library'))) : null, dirs = library?.items ?? [], more = moreShares(library?.host);
  const made = [], top = me.role === 'super';
  // An admin can give a new folder to somebody else. The super admin has none of its own.
  const others = admin ? (await all('people')).filter(p => p.key_id !== me.key_id) : [];
  const owner = others.length > 0 && h('select', { name: 'owner' }, h('option', { value: '' }, top ? 'Nobody yet' : 'Me'), others.map(p => h('option', { value: p.key_id }, p.label)));
  let adding;
  await dialog(close => {
    const rows = [], go = h('button.button.main', { type: 'submit' }, 'Add'), stop = button('Cancel', () => close());
    const wanted = () => rows.filter(r => !r.made && r.name() !== null);
    const recount = () => { error.hidden = true; const n = wanted().length; go.textContent = n > 1 ? `Add ${n} folders` : 'Add'; if (every) { every.checked = found.every(r => r.tick.checked); every.indeterminate = !every.checked && found.some(r => r.tick.checked); } };
    const row = r => { r.note = h('div.small', { role: 'status' }); rows.push(r); return r; };
    const found = dirs.map(d => {
      const tick = h('input', { type: 'checkbox', onchange: () => { name.hidden = !tick.checked; recount(); } });
      const name = h('input', { value: d.name, maxlength: '100', autocomplete: 'off', hidden: true, 'aria-label': `Name for ${d.name}` });
      const r = row({ tick, input: name, directory: d.directory, name: () => tick.checked ? name.value.trim() || d.name : null });
      r.line = h('div.pick', h('label', tick, h('span.grow', d.name, h('span.hint', d.items >= 1000 ? '1,000 items or more' : count(d.items, 'item')))), name, r.note);
      return r;
    });
    const every = found.length > 1 && h('input', { type: 'checkbox', onchange: () => {
      for (const r of found) if (!r.made) { r.tick.checked = every.checked; r.input.hidden = !every.checked; }
      recount();
    } });
    const fresh = h('div'), another = () => {
      const input = h('input', { name: 'name', maxlength: '100', autocomplete: 'off', placeholder: rows.length > found.length ? '' : 'Family', 'aria-label': 'Name of the new folder', oninput: recount });
      const r = row({ input, name: () => input.value.trim() || null });
      fresh.append(r.line = h('div.fresh', input, r.note));
      return input;
    };
    const first = another();
    const run = async some => {
      go.disabled = stop.disabled = true;
      let bad = 0;
      for (const r of some) {
        r.note.className = 'small soft';
        r.note.textContent = 'Adding…';
        try {
          made.push(await api('POST', 'folders', { name: r.name(), ...(r.directory && { directory: r.directory }), ...(owner && owner.value && { owner: owner.value }) }));
          r.made = true;
          r.input.disabled = true;
          if (r.tick) r.tick.disabled = true;
          r.note.className = 'small good';
          r.note.textContent = 'Added';
        } catch (x) {
          bad++;
          r.note.className = 'small bad';
          r.note.textContent = words(x);
        }
      }
      if (!bad) return close();
      go.disabled = stop.disabled = false;
      stop.textContent = made.length ? 'Close' : 'Cancel';
      recount();
      f.querySelector('.small.bad')?.scrollIntoView({ block: 'nearest' });
    };
    const f = h('form', { onsubmit: e => {
      e.preventDefault();
      const some = wanted();
      error.hidden = some.length > 0;
      if (some.length) adding = run(some);
    } });
    const error = h('p.bad', { hidden: true, role: 'alert' }, found.length ? 'Tick a folder, or name a new one.' : 'Give the folder a name.');
    add(f, h('h2', 'Add folders'),
      found.length > 0 && [h('div.row.between', h('b', 'Already on the server'), every && h('label.row.small', every, 'All of them')),
        h('p.small.soft', 'Nothing in them is copied or moved. Other programs can go on using them.'), h('div.picks', found.map(r => r.line))],
      more && h('details.spaced', h('summary', 'The share I want is not listed'), h('p.small', more)),
      h('b', found.length ? 'New, empty folders' : 'Name'), fresh,
      button([icon('plus'), 'Another new folder'], () => another().focus(), 'plain'),
      owner && field('Whose are they?', owner, 'The owner can change files and share the folder.'),
      error, h('div.actions', stop, go));
    if (!found.length) setTimeout(() => first.focus());
    return f;
  });
  // Escape closes the dialog also while folders are being added.
  await adding;
  if (!made.length) return;
  await done();
  if (made.length > 1) toast(`${made.length} folders were added.`);
  location.hash = `#/files/${made[0].folder_id}`;
}
