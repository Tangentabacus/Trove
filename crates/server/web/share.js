// Who may use a file, a directory or a folder, and what others share with you.
import { api, all, h, add, icon, button, attempt, confirm, dialog, query, size, ago, loading } from '/lib.js';

export const ROLES = [['viewer', 'Read only'], ['editor', 'Can edit'], ['owner', 'Full control']];
const pick = (now, props) => h('select', { 'aria-label': 'What they may do', ...props }, ROLES.map(([v, t]) => h('option', { value: v, selected: v === now }, t)));
const tick = (now, props) => h('label.row.small', h('input', { type: 'checkbox', checked: now, ...props }), 'Can download');

// The list of people with their rights, and a line to add one. `at` says where the list is and how one of its addresses looks.
function rights({ list, one, own, whole, download, file }) {
  const box = h('div.people');
  const draw = async () => {
    const [{ items }, people] = await Promise.all([api('GET', list), all('people')]);
    const here = items.filter(own), over = items.filter(i => !own(i));
    const save = (id, role, may, said) => attempt(() => api('PUT', one(id), { role, download: may }), said).then(draw);
    const row = i => {
      const role = pick(i.role, { onchange: () => save(i.key_id, role.value, i.download, 'Saved.') });
      return h('div.person', h('b.grow.cut', i.label), role, tick(i.download, { disabled: !download && !i.download, onchange: e => save(i.key_id, i.role, e.target.checked, 'Saved.') }),
        button('Remove', async () => {
          if (await confirm(`Stop sharing with ${i.label}?`, whole ? 'Files that are already on their computers stay there.' : 'It disappears from their list at once. What they have downloaded stays with them.', 'Stop sharing')) attempt(() => api('DELETE', one(i.key_id)), `${i.label} cannot open it any more.`).then(draw);
        }, 'plain'));
    };
    const left = people.filter(p => !here.some(i => i.key_id === p.key_id));
    const who = h('select', { 'aria-label': 'Share with', required: true }, h('option', { value: '' }, 'Choose a person'), left.map(p => h('option', { value: p.key_id }, p.label)));
    const role = pick('viewer'), may = tick(download, { disabled: !download }), box2 = may.querySelector('input');
    const about = h('p.small.soft'), go = button('Share', () => save(who.value, role.value, box2.checked, `Shared with ${who.selectedOptions[0].text}.`), 'main', { disabled: true });
    const tell = () => {
      go.disabled = !who.value;
      about.textContent = [
        { viewer: 'They can look, and change nothing.', editor: file ? 'They can also rename it and replace it with a newer version.' : 'They can also change, add and delete files.', owner: `They can also change it, share it with others and delete ${file ? 'it' : 'things for good'}.` }[role.value],
        box2.checked ? whole && 'Their computers can sync the folder.' : `They can open pictures, films, sound, text and PDFs in the browser, and no other files.${whole ? ' Their computers cannot sync the folder.' : ''} Whoever can see something can still save a copy of it.`,
      ].filter(Boolean).join(' ');
    };
    for (const e of [who, role, box2]) e.addEventListener('change', tell);
    tell();
    box.replaceChildren(...[
      ...here.map(row), !here.length && h('p.soft', 'Shared with nobody yet.'),
      over.length > 0 && h('p.small.soft', `Also open to ${over.map(i => `${i.label} (through ${i.path})`).join(', ')}.`),
      left.length ? h('div.person.new', who, role, may, go) : h('p.small.soft', people.length ? 'Everybody on this server is on the list.' : 'Nobody else has a key on this server yet. Whoever runs it can make one under Keys and computers.'),
      left.length > 0 && about,
    ].filter(Boolean));
  };
  attempt(() => loading(draw(), box));
  return box;
}

export const folderRights = folder => rights({
  list: `folders/${folder.folder_id}/access`, one: id => `folders/${folder.folder_id}/access/${id}`, own: () => true, whole: true, download: true,
});

export function share(folder, e, done) {
  const base = `folders/${folder.folder_id}`;
  return dialog(close => [h('h2', `Share ${e.name}`),
    rights({ list: `${base}/shares${query({ entry_id: e.entry_id })}`, one: id => `${base}/entries/${e.entry_id}/shares/${id}`, own: i => i.entry_id === e.entry_id, download: folder.download !== false, file: e.type === 'file' }),
    h('p.small.soft', `They find it under “Shared with me” on this page. ${folder.share ? '' : `Everyone who can use ${folder.name} can open it too. `}${folder.share ? '' : `To have files on their computer as well, share all of ${folder.name}.`}`),
    h('div.actions', button('Done', () => close(), 'main'))]).then(done);
}

export function sharedView(main, shares) {
  document.title = 'Shared with me – Trove';
  add(main, h('div.head', h('h1', 'Shared with me')),
    shares.length ? h('div.list', shares.map(s => h('div.item', icon(s.type === 'dir' ? 'folder' : 'file', s.type === 'dir' ? 'folder' : 'file'),
      h('span.grow', h('a.name.cut', { href: `#/files/${s.folder_id}` }, s.name), h('div.small.soft', `${s.shared_by} shared it ${ago(s.shared_at)}`)),
      h('span.size', s.type === 'file' ? size(s.size) : ''), h('span.when', [ROLES.find(r => r[0] === s.role)[1], s.download ? '' : ', no download'].join('')), h('span'))))
      : h('div.empty', icon('people'), h('div', 'Nobody has shared a single file or folder with you.')));
}
