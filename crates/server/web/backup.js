// The second copy of everything: how it goes, setting it up, and bringing a server back from it.
import { Failure, api, h, add, sign, button, attempt, confirm, form, field, size, count, ago, moment, wait, copy } from '/lib.js';

// How to give Trove another disk, by the system it runs on.
const mount = host => ({
  unraid: 'Edit the Trove container and set “Backup (optional)” to the disk or share, for example /mnt/disks/backup for a USB disk from Unassigned Devices, or /mnt/remotes/… for a share on another server.',
  synology: 'Connect the disk, then edit the container in Container Manager and add it under Volume with the path /backup.',
  docker: 'Add -v /path/of/the/disk:/backup when starting the container, or the same line under volumes in the compose file.',
}[host] ?? 'Connect the disk and mount it. Any other directory can be named in the setting TROVE_BACKUP when Trove starts.');

// The questions about cloud storage, also for the first page of a new server.
export function cloud(now = {}, first = false) {
  const text = (name, props = {}) => h('input', { name, value: now[name] ?? '', autocomplete: 'off', autocapitalize: 'off', spellcheck: 'false', ...props });
  return [
    h('p.small.soft', 'Any storage that speaks S3 works, such as Backblaze B2, Cloudflare R2, Wasabi, Amazon S3 or your own MinIO. Make a private bucket there, and a key that can read and write it.'),
    field('Address of the storage', text('endpoint', { required: true, placeholder: 's3.us-west-004.backblazeb2.com' }), 'The provider calls it the endpoint. For Amazon it is s3.REGION.amazonaws.com.'),
    field('Bucket', text('bucket', { required: true })),
    field('Key ID', text('access_key', { required: true })),
    field('Secret key', h('input', { type: 'password', name: 'secret_key', autocomplete: 'new-password', required: first || !now.bucket, placeholder: now.bucket ? 'Unchanged' : '' })),
    h('details', { open: !!(now.region || now.prefix) }, h('summary', 'More'), h('div', { class: 'more' },
      field('Region', text('region'), 'Only if the storage asks for one that is not in its address.'),
      field('Directory in the bucket', text('prefix'), 'If the bucket holds other things too.'))),
  ];
}

const keep = days => field('Keep replaced and deleted files in the backup for (days)', h('input', { type: 'number', name: 'keep_days', min: '1', max: '3650', required: true, value: days ?? 90 }));
const send = kind => ({ keep_days, encrypted, password2, saved, ...v }) => {
  if (encrypted && v.password !== password2) throw new Failure(0, { message: 'The two passwords are not the same.' });
  if (!encrypted) delete v.password;
  return api('PUT', 'backup', { kind, ...v, encrypted: !!encrypted, keep_days: +keep_days });
};

// Easy to copy from paper: no letters that look alike.
function strong() {
  const from = 'abcdefghjkmnpqrstuvwxyz23456789', out = [];
  while (out.length < 24) for (const n of crypto.getRandomValues(new Uint8Array(32))) if (n < 248 && out.length < 24) out.push(from[n % 31]);
  return out.join('').match(/.{4}/g).join('-');
}

// Whether to encrypt, and with which password. `b` is the backup there is so far.
function encryption(b) {
  const had = !!b.target && b.encrypted;
  const input = name => h('input', { type: 'password', name, minlength: '12', autocomplete: 'new-password', spellcheck: 'false', autocapitalize: 'off' });
  const one = input('password'), two = input('password2');
  const saved = h('input', { type: 'checkbox', name: 'saved' });
  const box = h('input', { type: 'checkbox', name: 'encrypted', checked: had });
  const made = h('div');
  const make = button('Make a strong one', () => {
    one.value = two.value = strong();
    made.replaceChildren(h('div.row.spaced', h('code.grow', one.value), button('Copy', () => copy(one.value))));
    need();
  });
  const more = h('div.more', had && h('p.small.soft', 'Leave this empty to keep the password as it is.'),
    field(had ? 'New password' : 'Password', one, 'At least 12 characters.'), field('The same again', two), make, made,
    h('p.small.warn.spaced', 'Without this password, nobody can open the backup when the server is gone, and nobody can reset it. Keep it somewhere other than on this server.'),
    h('label.row', saved, h('span.grow', 'I have saved the password in a safe place')));
  const change = h('p.small.soft', `The next backup starts from the beginning. The ${had ? 'encrypted one' : 'one that is not encrypted'} stays until you delete it.`);
  const need = () => {
    const now = box.checked && (!had || !!one.value || !!two.value);
    more.hidden = !box.checked;
    change.hidden = !b.target || box.checked === had;
    for (const e of [one, two, saved]) { e.required = now; e.disabled = !box.checked; }
  };
  for (const e of [box, one, two]) e.addEventListener('input', need);
  for (const e of [one, two]) e.addEventListener('input', () => made.replaceChildren());
  need();
  return [h('label.choice', box, h('span.grow', 'Encrypt the backup', h('span.hint', 'Good for cloud storage: nobody there can read your files or their names. The price: files open only with Trove and a password.'))), change, more];
}

function disk(b) {
  const at = b.target?.path ?? (b.choices.find(c => !c.same_disk) ?? b.choices[0])?.path;
  return form('Back up to a disk or share', [
    b.choices.map(c => h('label.choice', h('input', { type: 'radio', name: 'path', value: c.path, required: true, checked: c.path === at }),
      h('span.grow', h('span.mono', c.path), h('span.hint', `${size(c.free_bytes)} free of ${size(c.total_bytes)}${c.network ? ', on the network' : ''}`),
        c.same_disk && h('span.hint.warn', 'This is the disk that your files are on. If it breaks, the backup is lost with them.')))),
    encryption(b), keep(b.keep_days),
    h('details', h('summary', 'The disk I want is not here'), h('p.small', mount(b.host))),
  ], 'Start backing up', send('directory'));
}
const s3 = b => form('Back up to cloud storage', [...cloud(b.target?.kind === 's3' ? b.target : {}), encryption(b), keep(b.keep_days)], 'Start backing up', send('s3'));

// How far a copy, a check or a restore has come.
export function progress(p) {
  const what = { copying: 'Copying', checking: 'Reading the backup to check it', restoring: 'Bringing files back' }[p.doing];
  return h('div.spaced', h('div.row.between', h('span', `${what}…`), h('span.soft.small', p.total_files > 0 && `${p.files.toLocaleString()} of ${count(p.total_files, 'file')}, ${size(p.bytes)} of ${size(p.total_bytes)}`)),
    h('progress', { 'aria-label': what, ...(p.total_files > 0 && { max: Math.max(p.total_bytes, 1), value: p.total_bytes ? p.bytes : 1 }) }));
}

// One line for the overview.
export function brief(b) {
  if (b.restoring) return b.restoring.error ? `Bringing files back has stopped. ${b.restoring.error}` : 'Files are being brought back from the backup.';
  if (!b.target) return 'There is no second copy of your files.';
  return b.finished_at ? `Everything was last copied to ${b.where} ${ago(b.finished_at)}.` : `The first copy to ${b.where} is not finished yet.`;
}

export async function backup(main, me) {
  const admin = me.scopes.includes('admin'), top = me.top, box = h('div');
  document.title = 'Backup – Trove';
  add(main, h('div.head', h('h1.grow', 'Backup')), box);
  const change = b => b.target.kind === 's3' ? s3(b) : disk(b);
  const restore = async b => {
    if (!await confirm('Bring everything back from the backup?', [
      `Use this after a disk has died and you have put in a new one. Folders that are missing are filled from the backup of ${moment(b.finished_at)}. Folders that are still there keep their files.`,
      'People, keys, computers and settings go back to how they were then, but whatever you cut off since stays cut off. Computers connect again by themselves and send what the backup does not have.'], 'Bring it back')) return;
    if (await attempt(() => api('POST', 'backup/restore', {}))) await restarted(() => location.reload());
  };
  const state = b => {
    const p = b.progress, bad = b.error || b.restoring?.error;
    const stale = !p && b.finished_at && Date.now() - new Date(b.finished_at) > 3 * 864e5;
    const c = b.check;
    return h('div.card', h('div.row', sign(bad || stale || c?.damaged ? 'attention' : p || !b.finished_at ? 'syncing' : 'ok'),
      h('h2.grow', b.restoring ? 'Bringing files back' : bad ? 'The last backup did not finish' : b.finished_at ? 'Backed up' : 'Making the first backup')),
    bad && h('p.bad', bad), bad && h('p.small.soft', 'Trove tries again every hour.'),
    p && progress(p),
    h('table.spaced', h('tbody', [
      ['Where', b.where], ['Last finished', b.finished_at ? `${moment(b.finished_at)} (${ago(b.finished_at)})` : 'Not yet'],
      b.finished_at && ['Holds', `${count(b.files, 'file')}, ${size(b.bytes)}`],
      b.finished_at && ['Last checked', !c ? 'Not yet' : c.damaged ? `${ago(c.at)}: ${count(c.damaged, 'file')} damaged. The next backup copies ${c.damaged === 1 ? 'it' : 'them'} again.` : `${ago(c.at)}: the database opens, and ${count(c.files, 'file')} read back unchanged`],
      ['Encrypted', b.encrypted ? 'Yes, with your password' : 'No'],
      ['Keeps old files for', count(b.keep_days, 'day')],
    ].filter(Boolean).map(([k, v]) => h('tr', h('td.soft', k), h('td', v))))),
    b.encrypted && b.open_copy && !p && h('div.note.spaced', h('b', 'There is still a copy that is not encrypted'), h('p', 'It is in the directory trove-backup, beside the new one in trove-backup-encrypted. Anybody who can read that place can read it. Delete it when you no longer need it.')),
    b.left_out > 0 && h('details.spaced', h('summary', `${count(b.left_out, 'file')} could not be read, so the backup has no new copy`), b.examples.map(e => h('p.small.mono', e))),
    admin && !b.restoring && h('div.row.spaced', button('Back up now', () => attempt(() => api('POST', 'backup/run', {}), 'The backup starts in a moment.').then(load), 'main', { disabled: !!p }),
      top && button('Change', () => change(b).then(ok => ok && load())),
      top && button('Turn off', async () => {
        if (await confirm('Turn off the backup?', 'No more copies are made. What is in the backup stays there.', 'Turn off') && await attempt(() => api('DELETE', 'backup'), 'Turned off.')) load();
      })), admin && !top && !b.restoring && h('p.small.soft', 'Only the super admin can change it or bring files back.'));
  };
  const start = b => h('div.card', h('h2', 'Keep a second copy of everything'),
    h('p', 'Every night, Trove can copy your files and everything it needs itself to a second place. If the server or its disk dies, you can bring it all back from there.'),
    h('p', 'The copies are ordinary files that any computer can open, unless you choose to encrypt them. Files you replace or delete stay in the backup for a while. After each backup, Trove reads files back to check that they are sound.'),
    top ? h('div.row', b.choices.length > 0 && button('Use a disk or share', () => disk(b).then(ok => ok && load()), 'main'), button('Use cloud storage', () => s3(b).then(ok => ok && load()), b.choices.length ? '' : 'main'))
      : h('p.soft', 'The super admin can set it up.'),
    top && !b.choices.length && h('div.note.spaced', h('b', 'To use another disk, or a share on another server'), h('p', mount(b.host), ' It then appears here.')));
  let last;
  const load = async () => {
    const b = await api('GET', 'backup'), text = JSON.stringify(b);
    // Drawn again only after a change, so that nothing moves under the pointer.
    if (text === last) return;
    last = text;
    const open = !!box.querySelector('details.own')?.open;
    box.replaceChildren();
    add(box, b.target || b.restoring ? state(b) : start(b),
      b.finished_at && !b.restoring && h('div.card', h('h2', 'When something is lost'),
        h('p', h('b', 'One file or directory: '), 'look in “Deleted files” first. If it is not there, ', b.encrypted
          ? 'enter this on the machine that runs Trove. It copies everything with that text in its path to the directory from-backup in Trove’s data, earlier copies too. Delete that directory afterwards.'
          : 'copy it from the backup, where it has its own name under trove-backup/Files, or trove-backup/Older for earlier copies.'),
        b.encrypted && h('pre', 'docker exec trove /trove-server read-backup --to /data/from-backup "part of the name"'),
        h('p', h('b', 'The whole server: '), `install Trove on any machine, give it the backup${b.encrypted ? ' and its password' : ''}, and choose “Bring a server back” on its first page.`),
        h('p', h('b', 'A disk with folders on it: '), 'put in a new disk, and bring everything back here.'),
        top && h('p', button('Bring everything back', () => restore(b)))),
      b.target && h('p.small.soft', b.encrypted ? 'The backup opens only with its password. If you forget it while this server still runs, choose a new one under Change.' : 'Whoever can read the backup can read every file in it, so keep it as safe as the server.'),
      h('details.own', { open }, h('summary', 'I use a backup program of my own'), own));
  };
  const s = await api('GET', 'status');
  const own = h('div.more', h('p', 'Copy these directories with any tool, hidden files included. The snapshot of the database in them is written every night.'), h('pre', s.backup_paths.join('\n')),
    h('p.small.soft', `Last snapshot: ${ago(s.last_snapshot_at)}.`), admin && button('Write a snapshot now', () => attempt(() => api('POST', 'snapshot', {}), 'The snapshot is written.')));
  await load();
  (async () => {
    for (;;) {
      await wait(3000);
      if (!box.isConnected) return;
      if (!document.hidden) await load().catch(() => {});
    }
  })();
}

// The server starts again with what it got from the backup, which takes a few seconds.
async function restarted(done) {
  const app = document.getElementById('app');
  app.replaceChildren(h('div.center', h('div.panel', h('div.row', sign('syncing'), h('h1', 'Starting again')), h('p.spaced', 'Trove starts again with what the backup has. This page goes on by itself.'),
    h('p.small.soft', 'If the browser warns about the certificate, go on as you did the first time. The server has its old certificate back.'))));
  await wait(3000);
  for (let n = 0; n < 6; n++) {
    // The browser may not trust the old certificate yet, and says so only when the page is loaded again.
    const up = await api('GET', 'health', undefined, { token: '', tries: 1 }).catch(() => null);
    if (up?.status === 'ok') break;
    await wait(2000);
  }
  done();
}

// The first page of a new server leads here, for a server that has died. `page` draws one step.
export async function bringBack(page, code, back) {
  const { found } = await api('POST', 'setup/backup', { code }, { token: '' });
  const look = async from => {
    const b = await api('POST', 'setup/backup', { code, ...from }, { token: '' });
    if (b.found) {
      return page(1, 'Which backup?', [
        h('p', 'There are two in this place. If you chose a password for your backup, take the encrypted one. Somebody else who can write there could have added the other.'),
        b.found.map(f => h('label.choice', h('input', { type: 'radio', name: 'which', value: String(f.encrypted), required: true }),
          h('span.grow', f.encrypted ? 'Encrypted' : 'Not encrypted', h('span.hint', `${f.server_name}, ${moment(f.finished_at)}, ${count(f.files, 'file')}, ${size(f.bytes)}`)))),
      ], { run: v => look({ ...from, encrypted: v.which === 'true' }) }, choose);
    }
    if (b.locked) {
      return page(1, `Password of the backup of ${b.server_name}`, [
        h('p', `The backup of ${moment(b.finished_at)} is encrypted. Type the password that was chosen for it.`),
        field('Password', h('input', { type: 'password', name: 'password', required: true, autocomplete: 'off' })),
      ], { run: v => look({ ...from, encrypted: true, password: v.password }) }, choose);
    }
    page(2, `Bring back ${b.server_name}`, [
      h('p', `This is the backup of ${moment(b.finished_at)}.`),
      !b.encrypted && h('p.warn', 'It is not encrypted. If you chose a password for your backup, stop here: this is an older copy, or somebody else put it there.'),
      h('table', h('tbody', b.folders.map(f => h('tr', h('td', f.name), h('td.soft', `${count(f.files, 'file')}, ${size(f.bytes)}`))))),
      h('p.spaced', 'People, keys, computers and settings come back first, and then the files. You can sign in with your old key while the files are still coming.'),
      h('p.small', 'Did you cut off a computer or change a key after this backup was made? Do that again right after you sign in, under Users and Computers.'),
      h('p.small.soft', 'The old server must stay off from now on. Give this one the old address, and computers connect again by themselves.'),
    ], { text: 'Bring it back', run: async () => {
      await api('POST', 'setup/restore', { code, ...from, encrypted: b.encrypted }, { token: '', tries: 1 });
      await restarted(() => { history.replaceState(null, '', '#/backup'); location.reload(); });
    } }, choose);
  };
  const other = () => page(1, 'Backup in cloud storage', cloud({}, true), { run: v => look({ kind: 's3', ...v }) }, choose);
  const choose = () => page(1, 'Where is the backup?', [
    found.map((f, i) => h('label.choice', h('input', { type: 'radio', name: 'place', value: String(i), checked: !i }),
      h('span.grow', f.server_name, h('span.hint', h('span.mono', f.path)), h('span.hint', `${moment(f.finished_at)}, ${count(f.files, 'file')}, ${size(f.bytes)}${f.encrypted ? ', encrypted' : ', not encrypted'}`)))),
    h('label.choice', h('input', { type: 'radio', name: 'place', value: '', checked: !found.length }), h('span.grow', 'In cloud storage')),
    h('details', { open: !found.length }, h('summary', 'It is on a disk or share that is not listed'), h('p.small', 'In Docker, add the disk to the container as /backup and start it again. The disk has to hold the directory trove-backup or trove-backup-encrypted. Without Docker, mount the disk, or name its directory in TROVE_BACKUP.')),
  ], { run: v => found[v.place] ? look({ kind: 'directory', path: found[v.place].path, encrypted: found[v.place].encrypted }) : other() }, back);
  choose();
}
