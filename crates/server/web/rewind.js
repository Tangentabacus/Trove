// Putting a folder back to an earlier time, and answering what a mass change was.
import { api, h, button, sign, toast, attempt, dialog, field, query, words, count, moment, loading } from '/lib.js';

const when = { hour: 'An hour ago', day: 'A day ago', week: 'A week ago' }, ms = { hour: 36e5, day: 864e5, week: 6048e5 };
// What the browser's field for a date and time takes, in local time.
const local = t => new Date(t - new Date(t).getTimezoneOffset() * 6e4).toISOString().slice(0, 16);

// Asks for a time, says what going back to it would do, and does it. `dir` is a directory, or null for the whole folder.
export function rewind(folder, dir, reload) {
  const base = `folders/${folder.folder_id}/rewind`, name = dir ? dir.name : folder.name;
  return dialog(close => {
    const at = h('input', { type: 'datetime-local', max: local(Date.now()), value: local(Date.now() - ms.hour), onchange: () => look() });
    const says = h('div', { role: 'status' }), tick = h('input', { type: 'checkbox', onchange: () => draw() }), addedText = h('span');
    const also = h('label.row', { hidden: true }, tick, addedText);
    const go = button('Restore', () => act(), 'main', { disabled: true });
    let v = null, turn = 0;
    const draw = () => {
      const n = v.changed + v.deleted + v.moved + v.directories, line = (n, text) => n > 0 && h('li', `${count(n, 'file')} ${text}`);
      const added = [v.added && count(v.added, 'file'), v.added_directories && count(v.added_directories, 'folder')].filter(Boolean).join(' and ');
      also.hidden = !added;
      addedText.textContent = `Also move ${added} added since then to Deleted files`;
      says.replaceChildren(n || v.not_recoverable ? h('ul', line(v.changed, 'changed since then: the older version comes back'), line(v.deleted, 'deleted since then: back again'), line(v.moved, 'moved or renamed since then: back to the old place'),
        v.directories > 0 && h('li', `${count(v.directories, 'folder')} deleted, moved or renamed since then: back as before`),
        line(v.older, 'of these come back a little older, because the version of that very moment is not kept any more'),
        line(v.not_recoverable, 'cannot be brought back, because no older version is kept')) : h('p.soft', added ? 'Nothing was changed or deleted since then.' : 'Nothing is different since then.'));
      go.disabled = !(n || (added && tick.checked));
    };
    const look = async () => {
      const mine = ++turn, t = new Date(at.value);
      v = null;
      go.disabled = also.hidden = true;
      if (isNaN(t)) return says.replaceChildren();
      says.replaceChildren();
      let got, why;
      try { got = await loading(api('GET', `${base}${query({ at: t.toISOString(), entry_id: dir?.entry_id })}`), () => mine === turn && says); } catch (e) { why = words(e); }
      if (mine !== turn) return;
      // The server writes times in UTC.
      if (!got) return says.replaceChildren(h('p.soft', why.replace(/\d{4}-\d\d-\d\dT[\d:.]+Z/g, moment)));
      v = got;
      draw();
    };
    const act = async () => {
      go.disabled = at.disabled = tick.disabled = true;
      says.replaceChildren(h('p.soft', 'Restoring. With many files this can take a minute…'));
      const done = await attempt(() => api('POST', base, { at: v.at, entry_id: dir?.entry_id, remove_added: tick.checked }));
      close();
      if (!done) return;
      reload();
      let undone = false;
      const undo = button('Undo', async () => {
        if (undone) return;
        undone = true;
        if (await attempt(() => api('POST', base, { at: done.undo_at, entry_id: dir?.entry_id, remove_added: true }), 'It is as it was before.')) reload();
      }, 'plain');
      toast(h('div.row', h('span.grow', `${name} is as it was: ${moment(done.at)}.`), undo));
    };
    look();
    return [h('h2', `Restore ${name} to a date`), h('p', 'Every file in it goes back to how it was at that time, here and on every computer that syncs it. What is replaced stays available as an older version.'),
      field('Date and time', at), h('div.row', Object.keys(when).map(k => button(when[k], () => { at.value = local(Date.now() - ms[k]); look(); }))),
      says, also, h('div.actions', button('Cancel', () => close()), go)];
  });
}

const asks = {
  damaged: ['became unreadable at once', 'That is what ransomware does to files. Nothing more of it is passed on, so the good files are still here. If nobody did this on purpose, switch that computer off and have it checked before you put the files back.', 'Put the files back', 'Keep the changes'],
  changed: ['were changed at once', 'The server still has them as they were. Was that meant?', 'Put the files back', 'Keep the changes'],
  deleted: ['were deleted at once', 'The server still has them. Was that meant?', 'Put them back', 'Delete them everywhere'],
};
export const holds = async () => (await api('GET', 'holds').catch(() => ({ items: [] }))).items;
// The question about one held change, with its answers.
export function question(q, done) {
  const [what, text, no, yes] = asks[q.kind] ?? asks.changed;
  const answer = a => attempt(() => api('POST', `holds/${q.hold_id}/answer`, { answer: a }), a === 'undo' ? 'The files come back. The computer follows when it is on.' : 'The changes go through as soon as the computer tries again.').then(ok => ok && done());
  return h('div.note.said.bad', sign('attention'), h('div.grow', h('p', h('b', `${count(q.files, 'file')} in ${q.folder_name} ${what} on ${q.device_name}. `), text),
    h('details', h('summary.small', 'Show some of them'), h('pre.some', [...q.paths].sort().join('\n'))),
    h('div.row', button(no, () => answer('undo'), 'main'), button(yes, () => answer('allow')))));
}
