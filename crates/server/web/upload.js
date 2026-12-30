// Sends files the way every Trove client does: hash, ask what is missing, send that, then commit.
// Choosing the same files again after an interruption goes on where it stopped.
import { api, h, button, toast, words, size, count, ulid, enc, dialog, all } from '/lib.js';

const BLOCK = 4194304;

const pool = {
  workers: [], next: 0, waiting: new Map(), n: 0,
  hash(message) {
    if (!this.workers.length) {
      for (let i = Math.max(1, Math.min(4, (navigator.hardwareConcurrency || 2) - 1)); i > 0; i--) {
        const w = new Worker('/hasher.js');
        w.onmessage = ({ data }) => {
          const { ok, no } = this.waiting.get(data.id);
          this.waiting.delete(data.id);
          data.error ? no(new Error(data.error)) : ok(data.hash);
        };
        this.workers.push(w);
      }
    }
    return new Promise((ok, no) => {
      const id = ++this.n;
      this.waiting.set(id, { ok, no });
      this.workers[this.next++ % this.workers.length].postMessage({ id, ...message });
    });
  },
};

const unhex = s => Uint8Array.from({ length: s.length / 2 }, (_, i) => parseInt(s.substr(i * 2, 2), 16));

async function describe(file, stopped, step) {
  const blocks = new Array(Math.ceil(file.size / BLOCK));
  let i = 0;
  await Promise.all(Array.from({ length: Math.min(4, blocks.length) }, async () => {
    while (i < blocks.length && !stopped()) {
      const n = i++;
      const blob = file.slice(n * BLOCK, (n + 1) * BLOCK);
      blocks[n] = await pool.hash({ blob });
      step(blob.size);
    }
  }));
  if (stopped()) return null;
  const all = new Uint8Array(8 + 32 * blocks.length);
  new DataView(all.buffer).setBigUint64(0, BigInt(file.size), true);
  blocks.forEach((b, n) => all.set(unhex(b), 8 + 32 * n));
  // The list of blocks of a very large file is itself longer than a block, but only above 2 TB.
  return { content_hash: await pool.hash({ bytes: all.buffer }), size: file.size, blocks };
}

function frame(hash, position, blob) {
  const head = new Uint8Array(40), v = new DataView(head.buffer);
  head.set(unhex(hash));
  v.setUint32(32, position, true);
  v.setUint32(36, blob.size, true);
  return new Blob([head, blob]);
}

// Files and directories that were dropped or chosen, as {path, file} and {path} for empty directories.
export async function gather(transfer) {
  const out = [];
  const entries = [...transfer.items].map(i => i.webkitGetAsEntry?.()).filter(Boolean);
  const walk = async (e, at) => {
    if (e.isFile) return out.push({ path: at + e.name, file: await new Promise((ok, no) => e.file(ok, no)) });
    const r = e.createReader(), before = out.length;
    for (; ;) {
      const some = await new Promise((ok, no) => r.readEntries(ok, no));
      if (!some.length) break;
      for (const x of some) await walk(x, `${at}${e.name}/`);
    }
    if (out.length === before) out.push({ path: at + e.name });
  };
  for (const e of entries) await walk(e, '');
  return out;
}
export const chosen = files => [...files].map(file => ({ path: file.webkitRelativePath || file.name, file }));

const key = p => p.normalize('NFC').toLowerCase();
function another(path, taken) {
  const m = /^(.*\/)?(.+?)(\.[^./]*)?$/.exec(path);
  for (let n = 2; ; n++) {
    const p = `${m[1] ?? ''}${m[2]} (${n})${m[3] ?? ''}`;
    if (!taken.has(key(p))) return p;
  }
}

// The server takes the batches of one device in order, whichever upload or tab they come from.
let line = Promise.resolve(), last = 0;
function submit(folder, ops) {
  const send = () => api('POST', `folders/${folder}/ops`, { batch: last = Math.max(last + 1, Date.now()), ops }, { tries: 8 });
  const mine = line.then(() => navigator.locks ? navigator.locks.request('trove-ops', send) : send());
  line = mine.catch(() => {});
  return mine;
}

const jobs = new Set();
const changed = () => dispatchEvent(new Event('uploads'));
export const uploading = () => jobs.size;
addEventListener('beforeunload', e => { if (jobs.size) e.preventDefault(); });

// Into something shared one by one, files go whole and one after the other. Asking which blocks the server
// lacks would tell what is in the rest of the folder.
async function plainly(folder, top, items, done) {
  const base = `folders/${folder}`, control = new AbortController(), job = {};
  const bar = h('progress', { max: items.length, value: 0 }), at = h('div.small.soft.cut');
  const box = h('div.toast', h('div.row', h('b.grow.cut', `Uploading ${items.length === 1 ? items[0].path : count(items.length, 'item')}`), button('Stop', () => control.abort(), 'plain')), bar, at);
  document.getElementById('toasts').append(box);
  jobs.add(job);
  changed();
  const problems = [];
  for (const i of items) {
    if (control.signal.aborted) break;
    at.textContent = i.path;
    try {
      if (!i.file) await api('POST', `${base}/entries`, { path: top + i.path });
      else {
        const v = await api('PUT', `${base}/files?path=${enc(top + i.path)}${i.old ? `&base_content=${i.old.content_hash}` : ''}`, i.file, { signal: control.signal });
        if (v.status.startsWith('conflict')) problems.push(`${i.path} was changed by someone else at the same time. Both were kept.`);
      }
    } catch (e) {
      if (e.name !== 'AbortError') problems.push(`${i.path}: ${words(e)}`);
    }
    bar.value++;
    done?.();
  }
  box.remove();
  jobs.delete(job);
  changed();
  if (control.signal.aborted) toast('Stopped.');
  else if (problems.length) toast(h('div', h('b', 'Not everything went well'), problems.slice(0, 5).map(p => h('div.small', p))), true);
  else toast(`Uploaded ${items.length === 1 ? items[0].path : count(items.length, 'item')}.`);
}

// Uploads `items` into the directory `parent` ({entry_id, path}, or null for the top level).
export async function upload(folder, parent, items, done) {
  if (!items.length) return;
  // A new version of one shared file, which has nothing beside it to look through.
  if (items[0].old) return plainly(folder, '/', items, done);
  const base = `folders/${folder}`;
  const top = parent ? parent.path + '/' : '/';
  // What is there already, by path below the target.
  const there = new Map();
  const note = list => list.forEach(e => there.set(key(e.path.slice(top.length)), e));
  note(await all(`${base}/entries?limit=1000&path=${enc(top)}`));
  for (const name of new Set(items.filter(i => i.path.includes('/')).map(i => key(i.path.split('/')[0])))) {
    const d = there.get(name);
    if (d?.type === 'dir') note(await all(`${base}/entries?limit=1000&recursive=true&parent_id=${d.entry_id}`));
  }
  const clash = items.filter(i => i.file && there.get(key(i.path))?.type === 'file');
  if (clash.length) {
    const names = clash.slice(0, 3).map(c => c.path).join(', ') + (clash.length > 3 ? ' …' : '');
    const answer = await dialog(close => [
      h('h2', clash.length === 1 ? 'That file is already here' : `${clash.length} of these files are already here`),
      h('p', names),
      h('p.soft', 'Replacing keeps the old content in the version history.'),
      h('div.actions', button('Cancel', () => close()), button('Skip them', () => close('skip')),
        button('Keep both', () => close('both')), button('Replace', () => close('replace'), 'main')),
    ]);
    if (!answer) return;
    for (const c of clash) {
      if (answer === 'skip') items.splice(items.indexOf(c), 1);
      if (answer === 'both') { c.path = another(c.path, there); there.set(key(c.path), {}); }
      if (answer === 'replace') c.old = there.get(key(c.path));
    }
    if (!items.length) return;
  }

  if (folder.startsWith('shr_')) return plainly(folder, top, items, done);

  const total = items.reduce((n, i) => n + (i.file?.size ?? 0), 0) * 2 || 1;
  let moved = 0, finished = 0, stop = false;
  const control = new AbortController();
  const bar = h('progress', { max: 1, value: 0 }), progress = h('div.small.soft', 'Reading files…');
  const box = h('div.toast', h('div.row', h('b.grow.cut', `Uploading ${items.length === 1 ? items[0].path : count(items.length, 'item')}`),
    button('Stop', () => { stop = true; control.abort(); }, 'plain')), bar, progress);
  document.getElementById('toasts').append(box);
  const job = {};
  jobs.add(job);
  changed();
  const move = n => {
    moved += n;
    bar.value = Math.min(1, moved / total);
  };
  const problems = [];

  // Directories get their IDs here, so that files can be put into them in the same batch.
  const dirs = new Map([['', parent?.entry_id ?? null]]);
  const ops = [];
  const dir = path => {
    const k = key(path);
    if (dirs.has(k)) return dirs.get(k);
    const known = there.get(k);
    if (known?.type === 'dir') { dirs.set(k, known.entry_id); return known.entry_id; }
    const cut = path.lastIndexOf('/');
    const up = dir(path.slice(0, Math.max(0, cut)));
    const id = ulid('ent_');
    ops.push({ op: 'create', entry_id: id, type: 'dir', parent_id: up, name: path.slice(cut + 1) });
    dirs.set(k, id);
    return id;
  };

  let committing = Promise.resolve();
  const commit = () => {
    const some = ops.splice(0, 1000);
    if (!some.length) return committing;
    committing = committing.then(async () => {
      const v = await submit(folder, some);
      v.results.forEach((r, i) => {
        const op = some[i];
        if (r.status === 'rejected') problems.push(`${op.name ?? 'A file'}: ${{ invalid_name: 'the name cannot be used', too_deep: 'it is too deep' }[r.reason] ?? r.reason}`);
        if (r.status.startsWith('conflict')) problems.push(`${op.name ?? 'A file'} was changed by someone else at the same time. Both were kept.`);
        // A directory that somebody made a moment ago is that one from now on.
        if (op.op === 'create' && r.entry_id !== op.entry_id) for (const [k, id] of dirs) if (id === op.entry_id) dirs.set(k, r.entry_id);
      });
      done?.();
    });
    return committing;
  };

  const send = async (some) => {
    // `some` holds described files. Ask what is missing, and send it in requests of a sensible size.
    const contents = [...new Map(some.map(s => [s.data.content_hash, s.data])).values()];
    const files = new Map(some.map(s => [s.data.content_hash, s.item.file]));
    for (let round = 0; round < 3; round++) {
      const { uploads } = await api('POST', `${base}/uploads`, { contents }, { signal: control.signal, tries: 8 });
      const parts = [];
      for (const u of uploads) {
        for (const [a, b] of u.needed) for (let i = a; i <= b; i++) parts.push([u.content_hash, i, files.get(u.content_hash).slice(i * BLOCK, (i + 1) * BLOCK)]);
      }
      if (!parts.length) break;
      const requests = [];
      let now = [], bytes = 0;
      for (const p of parts) {
        now.push(p);
        bytes += p[2].size;
        if (bytes >= 2 * BLOCK || now.length >= 500) { requests.push(now); now = []; bytes = 0; }
      }
      if (now.length) requests.push(now);
      let i = 0;
      await Promise.all(Array.from({ length: 4 }, async () => {
        while (i < requests.length && !stop) {
          const r = requests[i++];
          await api('POST', `${base}/blocks`, new Blob(r.map(p => frame(...p))), { signal: control.signal, tries: 8 });
          if (round === 0) move(r.reduce((n, p) => n + p[2].size, 0));
        }
      }));
      if (stop) return;
    }
    for (const { item, data } of some) {
      const cut = item.path.lastIndexOf('/');
      const mtime = new Date(item.file.lastModified).toISOString();
      if (item.old) ops.push({ op: 'modify', entry_id: item.old.entry_id, base_content: item.old.content_hash, mtime, ...data });
      else ops.push({ op: 'create', entry_id: ulid('ent_'), type: 'file', parent_id: dir(item.path.slice(0, Math.max(0, cut))), name: item.path.slice(cut + 1), mtime, ...data });
      finished++;
    }
    progress.textContent = items.length === 1 ? size(items[0].file.size) : `${finished.toLocaleString()} of ${count(items.length, 'item')}`;
    await commit();
  };

  try {
    items.filter(i => !i.file).forEach(i => dir(i.path));
    let some = [], bytes = 0;
    const flights = new Set();
    const flush = async () => {
      const now = some;
      [some, bytes] = [[], 0];
      const f = send(now).finally(() => flights.delete(f));
      flights.add(f);
      if (flights.size >= 3) await Promise.race(flights);
    };
    for (const item of items.filter(i => i.file)) {
      if (stop) break;
      let data;
      try {
        data = await describe(item.file, () => stop, move);
      } catch (e) {
        problems.push(`${item.path} cannot be read: ${e.message}`);
        continue;
      }
      if (!data) break;
      some.push({ item, data });
      bytes += item.file.size;
      if (bytes >= 32 * BLOCK || some.length >= 500) await flush();
    }
    if (!stop) {
      if (some.length) await flush();
      while (flights.size) await Promise.all(flights);
      while (ops.length) await commit();
      await committing;
      box.remove();
      if (problems.length) toast(h('div', h('b', `Uploaded, with ${count(problems.length, 'remark')}`), problems.slice(0, 5).map(p => h('div.small', p))), true);
      else toast(`Uploaded ${items.length === 1 ? items[0].path : count(items.length, 'item')}.`);
    } else {
      await Promise.allSettled(flights);
      toast('Stopped. To go on later, choose the same files again.');
    }
  } catch (e) {
    control.abort();
    stop = true;
    if (e.name !== 'AbortError') toast(`The upload stopped. ${words(e)} To go on, choose the same files again.`, true);
    else toast('Stopped. To go on later, choose the same files again.');
  }
  box.remove();
  jobs.delete(job);
  changed();
  done?.();
}
