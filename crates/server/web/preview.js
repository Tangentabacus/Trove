// Looking into files of many kinds, and changing text. Only admins get this.
// Whatever is in a file is somebody else's: it is only ever shown as text, or by the browser's own viewers
// from an address that cannot run anything (transfer.rs). Nothing here makes markup or links out of it.
import { api, h, button, toast, attempt, dialog, confirm, words, size, count, query, enc, icon, loading } from '/lib.js';
import { link, download } from '/files.js';

const ending = name => /\.([^.]+)$/.exec(name.toLowerCase())?.[1] ?? '';
const of = (...ends) => new Set(ends.join(' ').split(' '));
const PICTURES = of('jpg jpeg png gif webp avif bmp heic'), FILMS = of('mp4 m4v mov webm mkv ogv'), SOUNDS = of('mp3 m4a aac ogg opus oga flac wav');
const KB = 1024, MB = 1024 * KB, MOST_TEXT = MB, MOST_EDIT = 2 * MB, MOST_PART = 32 * MB, ROWS = 1000, COLUMNS = 60;

// Reading -------------------------------------------------------------------------

async function read(e, from, to) {
  to = Math.min(to, e.size);
  if (from >= to) return new Uint8Array();
  const r = await api('GET', `folders/${e.folder_id}/entries/${e.entry_id}/content${query({ version_id: e.version_id })}`, undefined, { raw: true, headers: { range: `bytes=${from}-${to - 1}` } });
  return new Uint8Array(await r.arrayBuffer());
}

// Bytes as text, or null if they are none. `cut` says that more follows, so that half a letter at the end is no fault.
function decode(data, cut) {
  const starts = (...b) => b.every((x, i) => data[i] === x);
  const as = starts(0xef, 0xbb, 0xbf) ? 'utf-8' : starts(0xff, 0xfe) ? 'utf-16le' : starts(0xfe, 0xff) ? 'utf-16be' : null;
  try {
    if (!as && data.includes(0)) return null;
    return { text: new TextDecoder(as ?? 'utf-8', { fatal: true }).decode(data, { stream: cut }), as: as ?? 'utf-8', mark: !!as };
  } catch {
    if (as || data.some(b => b < 9 || (b > 13 && b < 32 && b !== 27))) return null;
    return { text: new TextDecoder('windows-1252').decode(data), as: 'windows-1252', old: true };
  }
}
function encode(text, { as, mark }) {
  if (mark) text = '\ufeff' + text;
  if (as === 'utf-8') return new Blob([text]);
  const v = new DataView(new ArrayBuffer(text.length * 2));
  for (let i = 0; i < text.length; i++) v.setUint16(i * 2, text.charCodeAt(i), as === 'utf-16le');
  return new Blob([v]);
}

async function inflate(data, most) {
  const reader = new Blob([data]).stream().pipeThrough(new DecompressionStream('deflate-raw')).getReader();
  const parts = [];
  for (let n = 0; ;) {
    const { value, done } = await reader.read();
    if (done) break;
    n += value.length;
    // A small file can unpack to any size.
    if (n > most) { reader.cancel().catch(() => {}); throw new Error('It is too large to show here.'); }
    parts.push(value);
  }
  return new Uint8Array(await new Blob(parts).arrayBuffer());
}

// What is in a zip, which Office documents are too. Reads only the parts that are needed.
async function unzip(e) {
  const bad = () => new Error('It is not a whole zip file.');
  const small = e.size <= 8 * MB && await read(e, 0, e.size);
  const at = async (from, to) => small ? small.subarray(from, to) : read(e, from, to);
  const view = b => new DataView(b.buffer, b.byteOffset, b.byteLength);
  // The first bytes are asked for first, because that is what the log counts as opening.
  if (e.size < 22 || view(await at(0, 4)).getUint16(0, true) !== 0x4b50) throw bad();
  const from = Math.max(0, e.size - 65557), tail = await at(from, e.size), t = view(tail);
  let i = tail.length - 22;
  while (i >= 0 && t.getUint32(i, true) !== 0x06054b50) i--;
  if (i < 0) throw bad();
  let n = t.getUint16(i + 10, true), length = t.getUint32(i + 12, true), start = t.getUint32(i + 16, true);
  if (start === 0xffffffff || n === 0xffff) {
    if (i < 20 || t.getUint32(i - 20, true) !== 0x07064b50) throw bad();
    const where = Number(t.getBigUint64(i - 12, true)), big = view(await at(where, where + 56));
    if (big.byteLength < 56) throw bad();
    [n, length, start] = [32, 40, 48].map(p => Number(big.getBigUint64(p, true)));
  }
  const dir = await at(start, start + Math.min(length, 8 * MB)), d = view(dir), items = [];
  for (let p = 0; p + 46 <= dir.length && d.getUint32(p, true) === 0x02014b50;) {
    const [a, b, c] = [28, 30, 32].map(x => d.getUint16(p + x, true));
    const name = new TextDecoder(d.getUint16(p + 8, true) & 0x800 ? 'utf-8' : 'windows-1252').decode(dir.subarray(p + 46, p + 46 + a));
    items.push({ name, method: d.getUint16(p + 10, true), packed: d.getUint32(p + 20, true), size: d.getUint32(p + 24, true), start: d.getUint32(p + 42, true), locked: !!(d.getUint16(p + 8, true) & 1) });
    p += 46 + a + b + c;
  }
  const part = async name => {
    const f = items.find(i => i.name === name);
    if (!f || f.locked) return null;
    const head = view(await at(f.start, f.start + 30));
    if (head.byteLength < 30 || head.getUint32(0, true) !== 0x04034b50 || f.packed > MOST_PART) throw bad();
    const go = f.start + 30 + head.getUint16(26, true) + head.getUint16(28, true), data = await at(go, go + f.packed);
    return f.method === 8 ? inflate(data, MOST_PART) : data;
  };
  const xml = async name => {
    const data = await part(name);
    if (!data) return null;
    const text = new TextDecoder().decode(data);
    // Office never writes one, and it could hold a text that grows without end.
    if (/<!DOCTYPE/i.test(text)) throw bad();
    const doc = new DOMParser().parseFromString(text, 'application/xml');
    if (doc.querySelector('parsererror')) throw bad();
    return doc;
  };
  return { items, n, xml };
}

// Showing -------------------------------------------------------------------------

const every = (e, name) => [...e.getElementsByTagNameNS('*', name)];
const child = (e, name) => [...(e?.children ?? [])].find(c => c.localName === name);
const attr = (e, name) => e && [...e.attributes].find(a => a.localName === name)?.value;
const more = what => h('p.soft.small', `Only the beginning is shown${what ? `: ${what}` : ''}. Download the file to see all of it.`);
const table = (rows, cut) => {
  const wide = Math.min(COLUMNS, rows.reduce((n, r) => Math.max(n, r.length), 0));
  return h('div', h('table.sheet', rows.slice(0, ROWS).map((r, i) => h('tr', h('th', i + 1), Array.from({ length: wide }, (_, c) => h('td', r[c] ?? ''))))),
    (cut || rows.length > ROWS || rows.some(r => r.length > COLUMNS)) && more());
};

// Letters that nobody sees, and that make a text or a name read differently from what it is.
const HIDDEN = /[\u202a-\u202e\u2066-\u2069\u200b\u2060]/;

function plain(text, wrap) {
  if (wrap) return h('pre.text.wrap', text);
  const lines = text.split('\n').length;
  return h('div.lines', h('pre.numbers', { 'aria-hidden': 'true' }, Array.from({ length: lines }, (_, i) => i + 1).join('\n')), h('pre.text', { tabindex: '0' }, text));
}

function separated(text, name) {
  const first = text.slice(0, text.indexOf('\n') < 0 ? undefined : text.indexOf('\n'));
  const mark = ending(name) === 'tsv' ? '\t' : [',', ';', '\t', '|'].map(m => [first.split(m).length, m]).sort((a, b) => b[0] - a[0])[0][1];
  const rows = [];
  let row = [], cell = '', quoted = false;
  for (let i = 0; i < text.length && rows.length <= ROWS; i++) {
    const c = text[i];
    if (quoted) {
      if (c !== '"') cell += c;
      else if (text[i + 1] === '"') { cell += c; i++; } else quoted = false;
    } else if (c === '"' && !cell) quoted = true;
    else if (c === mark) { row.push(cell); cell = ''; } else if (c === '\n') { rows.push([...row, cell]); row = []; cell = ''; } else if (c !== '\r') cell += c;
  }
  if (cell || row.length) rows.push([...row, cell]);
  return table(rows);
}

function inline(text) {
  const out = [];
  const marks = /`([^`]+)`|\*\*(.+?)\*\*|__(.+?)__|\*([^*\s][^*]*)\*|(!?)\[([^\]]*)\]\(([^)\s]+)[^)]*\)/g;
  let from = 0;
  for (const m of text.matchAll(marks)) {
    out.push(text.slice(from, m.index));
    from = m.index + m[0].length;
    if (m[1]) out.push(h('code', m[1]));
    else if (m[2] || m[3]) out.push(h('b', m[2] ?? m[3]));
    else if (m[4]) out.push(h('i', m[4]));
    // Where a link leads is shown, and not opened.
    else out.push(m[5] ? h('span.tag', `Picture: ${m[6] || m[7]}`) : h('span', m[6], h('span.soft', ` (${m[7]})`)));
  }
  return [...out, text.slice(from)];
}
function markdown(text) {
  const out = [], lines = text.replace(/\r/g, '').split('\n');
  const isItem = l => /^\s*([-*+]|\d+[.)])\s+/.test(l);
  for (let i = 0; i < lines.length;) {
    const l = lines[i], head = /^(#{1,6})\s+(.*?)#*$/.exec(l), fence = /^\s*(```|~~~)/.exec(l);
    const take = test => { const some = []; while (i < lines.length && test(lines[i])) some.push(lines[i++]); return some; };
    if (fence) {
      i++;
      out.push(h('pre', take(x => !x.trim().startsWith(fence[1])).join('\n')));
      i++;
    } else if (head) { out.push(h(`h${Math.min(6, head[1].length + 1)}`, inline(head[2]))); i++; } else if (/^\s*([-*_])(\s*\1){2,}\s*$/.test(l)) { out.push(h('hr')); i++; } else if (isItem(l)) out.push(h(/^\s*\d/.test(l) ? 'ol' : 'ul', take(isItem).map(x => h('li', inline(x.replace(/^\s*([-*+]|\d+[.)])\s+/, ''))))));
    else if (l.startsWith('>')) out.push(h('blockquote', inline(take(x => x.startsWith('>')).map(x => x.replace(/^>\s?/, '')).join('\n'))));
    else if (l.startsWith('|')) out.push(h('table', take(x => x.startsWith('|')).filter(x => !/^[|\s:-]+$/.test(x)).map((x, n) => h('tr', x.trim().replace(/^\||\|$/g, '').split('|').map(c => h(n ? 'td' : 'th', inline(c.trim())))))));
    else if (!l.trim()) i++;
    else {
      const some = [lines[i++]];
      while (i < lines.length && lines[i].trim() && !/^(#{1,6}\s|>|\||\s*(```|~~~))/.test(lines[i]) && !isItem(lines[i])) some.push(lines[i++]);
      out.push(h('p', inline(some.join('\n'))));
    }
  }
  return h('div.page', out);
}

async function word(e) {
  const body = every((await (await unzip(e)).xml('word/document.xml')) ?? new Document(), 'body')[0];
  if (!body) throw new Error('There is no text in it that can be shown here.');
  let left = 5000;
  const on = (r, what) => { const x = child(child(r, 'rPr'), what); return x && !['0', 'false', 'none'].includes(attr(x, 'val')); };
  const run = r => {
    const some = [...r.children].map(c => c.localName === 't' ? c.textContent : c.localName === 'tab' ? '\t' : c.localName === 'br' ? h('br') : ['drawing', 'pict'].includes(c.localName) ? h('span.tag', 'Picture') : null);
    return on(r, 'b') ? h('b', some) : on(r, 'i') ? h('i', some) : some;
  };
  const block = x => {
    if (left-- <= 0) return null;
    if (x.localName === 'tbl') return h('table', [...x.children].filter(r => r.localName === 'tr').map(r => h('tr', [...r.children].filter(c => c.localName === 'tc').map(c => h('td', [...c.children].map(block))))));
    if (x.localName === 'sdt') return [...(child(x, 'sdtContent')?.children ?? [])].map(block);
    if (x.localName !== 'p') return null;
    const props = child(x, 'pPr'), level = /^(?:heading|Heading)\s?(\d)|^(Title)/.exec(attr(child(props, 'pStyle'), 'val') ?? '');
    return h(level ? `h${Math.min(6, Number(level[1] ?? 1) + 1)}` : 'p', child(props, 'numPr') && '• ', every(x, 'r').map(run));
  };
  const made = h('div.page', [...body.children].map(block));
  if (left <= 0) made.append(more());
  return { node: made, about: 'The text of the document, without its layout.' };
}

const DATES = new Set([14, 15, 16, 17, 18, 19, 20, 21, 22, 45, 46, 47]);
async function sheets(e) {
  const zip = await unzip(e), book = await zip.xml('xl/workbook.xml'), links = await zip.xml('xl/_rels/workbook.xml.rels');
  if (!book || !links) throw new Error('There are no tables in it that can be shown here.');
  const texts = every((await zip.xml('xl/sharedStrings.xml')) ?? new Document(), 'si').map(si => every(si, 't').filter(t => t.parentNode.localName !== 'rPh').map(t => t.textContent).join(''));
  const styles = await zip.xml('xl/styles.xml'), own = new Map(styles ? every(styles, 'numFmt').map(f => [Number(attr(f, 'numFmtId')), attr(f, 'formatCode') ?? '']) : []);
  const dated = styles ? [...(every(styles, 'cellXfs')[0]?.children ?? [])].map(x => {
    const n = Number(attr(x, 'numFmtId'));
    return DATES.has(n) || /[ymdhs]/i.test((own.get(n) ?? '').replace(/"[^"]*"|\[[^\]]*\]|\\./g, ''));
  }) : [];
  const since = Date.UTC(1899, 11, 30) + (['1', 'true'].includes(attr(every(book, 'workbookPr')[0], 'date1904')) ? 1462 * 864e5 : 0);
  const value = c => {
    const v = child(c, 'v')?.textContent ?? '', type = attr(c, 't');
    if (type === 's') return texts[v] ?? '';
    if (type === 'inlineStr') return every(c, 't').map(t => t.textContent).join('');
    if (type === 'b') return v === '1' ? 'TRUE' : 'FALSE';
    if (v !== '' && !type && dated[attr(c, 's')]) {
      const d = new Date(since + Math.round(v * 86400) * 1000);
      if (!isNaN(d)) return d.toISOString().replace('T', ' ').slice(...(v < 1 ? [11, 16] : [0, v % 1 ? 16 : 10]));
    }
    // 0.1 + 0.2 is kept as it was calculated, and nobody writes it that way.
    return v !== '' && (!type || type === 'n') && isFinite(v) ? String(Number(Number(v).toPrecision(15))) : v;
  };
  const list = every(book, 'sheet').map(s => ({ name: attr(s, 'name'), id: [...s.attributes].find(a => a.localName === 'id' && a.prefix)?.value }));
  const place = h('div.grow.scroll');
  const open = async (s, tab) => {
    tabs.querySelectorAll('button').forEach(b => b.setAttribute('aria-pressed', b === tab));
    const to = attr(every(links, 'Relationship').find(r => attr(r, 'Id') === s.id), 'Target') ?? '';
    const doc = await zip.xml(to.startsWith('/') ? to.slice(1) : `xl/${to}`);
    const rows = [], all = doc ? every(doc, 'row') : [];
    let cut = all.length > ROWS;
    for (const r of all.slice(0, ROWS)) {
      // Empty rows are left out of the file, so a row further down can come early.
      const n = Number(attr(r, 'r')) || rows.length + 1;
      if (!(n >= 1 && n <= ROWS)) { cut = true; continue; }
      const row = rows[Math.floor(n) - 1] = [];
      for (const c of r.children) {
        const at = [...(/^[A-Z]+/.exec(attr(c, 'r') ?? '')?.[0] ?? '')].reduce((n, l) => n * 26 + l.charCodeAt(0) - 64, 0) - 1;
        if (at < COLUMNS) row[at < 0 ? row.length : at] = value(c);
      }
    }
    place.replaceChildren(all.length ? table(Array.from(rows, r => r ?? []), cut) : h('p.soft', 'This sheet is empty.'));
  };
  const tabs = h('div.row.tabs', list.map(s => button(s.name, x => attempt(() => open(s, x.currentTarget)), 'plain')));
  if (list.length) await open(list[0], tabs.firstChild);
  return { node: h('div.sheets', list.length > 1 && tabs, place), about: 'The values of the tables, without formulas and colors.' };
}

async function slides(e) {
  const zip = await unzip(e), deck = await zip.xml('ppt/presentation.xml'), links = await zip.xml('ppt/_rels/presentation.xml.rels');
  if (!deck || !links) throw new Error('There is no text in it that can be shown here.');
  const ids = every(deck, 'sldId').map(s => [...s.attributes].find(a => a.localName === 'id' && a.prefix)?.value), out = [];
  for (const [n, id] of ids.slice(0, 200).entries()) {
    const doc = await zip.xml(`ppt/${attr(every(links, 'Relationship').find(r => attr(r, 'Id') === id), 'Target')}`);
    const lines = doc ? every(doc, 'p').map(p => every(p, 't').map(t => t.textContent).join('')).filter(Boolean) : [];
    out.push(h('section', h('h3', `Slide ${n + 1}`), lines.length ? lines.map(l => h('p', l)) : h('p.soft', 'No text')));
  }
  return { node: h('div.page', out, ids.length > 200 && more()), about: 'The text of the slides, without pictures and layout.' };
}

async function packed(e) {
  const { items, n } = await unzip(e), files = items.filter(i => !i.name.endsWith('/'));
  return {
    node: h('div.page', h('table', h('tr', h('th', 'Name'), h('th', 'Size')), files.slice(0, 2000).map(i => h('tr', h('td.mono', i.name, i.locked && h('span.tag', 'with a password')), h('td', i.size === 0xffffffff ? 'over 4 GB' : size(i.size))))), (files.length > 2000 || items.length < n) && more()),
    about: `${count(files.length, 'file')} in it. Nothing is unpacked.`,
  };
}

function raw(data) {
  const lines = [];
  for (let i = 0; i < Math.min(data.length, 4096); i += 16) {
    const some = [...data.subarray(i, i + 16)];
    lines.push(`${i.toString(16).padStart(6, '0')}  ${some.map(b => b.toString(16).padStart(2, '0')).join(' ').padEnd(47)}  ${some.map(b => b > 31 && b < 127 ? String.fromCharCode(b) : '·').join('')}`);
  }
  return { node: h('pre.text', { tabindex: '0' }, lines.join('\n')), about: 'There is no preview for this kind of file. These are its first bytes.' };
}

const FORMATTED = {
  md: markdown, markdown, csv: separated, tsv: separated,
  json: t => plain(JSON.stringify(JSON.parse(t), null, 2)),
};
// A text, with a way to see it as it is meant to look, where there is one.
async function text(e) {
  const data = await read(e, 0, MOST_TEXT), cut = e.size > MOST_TEXT, t = decode(data, cut);
  if (!t) return raw(data);
  const box = h('div.grow.scroll'), nice = !cut && FORMATTED[ending(e.name)];
  let how = nice ? 'nice' : 'plain';
  const draw = () => {
    let made;
    try { made = how === 'nice' ? nice(t.text, e.name) : null; } catch { how = 'plain'; }
    box.replaceChildren(...[made ?? plain(t.text, how === 'wrap'), cut && more(`${size(MOST_TEXT)} of ${size(e.size)}`)].filter(Boolean));
    tools.forEach(b => b.setAttribute('aria-pressed', b.dataset.how === how));
  };
  const tools = [nice && ['nice', 'Formatted'], ['plain', 'As it is'], ['wrap', 'Wrap lines']].filter(Boolean).map(([w, name]) => button(name, () => { how = w; draw(); }, 'plain', { 'data-how': w }));
  draw();
  return {
    node: box, tools, editable: !t.old && !cut, about: [
      HIDDEN.test(t.text) && 'Careful: this text has invisible letters that can make it read differently from what it is.',
      t.old && 'It is in an old encoding, so it can be shown but not changed here.'].filter(Boolean).join(' '),
  };
}

function picture(src, name, onerror) {
  let turn = 0;
  const img = h('img', { src, alt: name, onerror, onload: () => { about.textContent = `${img.naturalWidth.toLocaleString()} × ${img.naturalHeight.toLocaleString()}`; } });
  const box = h('div.picture', img), about = h('span');
  const zoom = button('Actual size', () => { const on = box.classList.toggle('full'); zoom.textContent = on ? 'Fit to window' : 'Actual size'; }, 'plain');
  img.addEventListener('click', () => zoom.click());
  return { node: box, about, tools: [zoom, button('Turn', () => { box.classList.remove(`turn${turn}`); turn = (turn + 1) % 4; box.classList.add(`turn${turn}`); }, 'plain')] };
}

const OFFICE = { docx: word, docm: word, xlsx: sheets, xlsm: sheets, pptx: slides, pptm: slides, zip: packed };

// Gives {node, tools, about, editable} for a file. `fail` is for what goes wrong later, in the browser's own viewers.
async function look(e, fail, urls) {
  const end = ending(e.name), onerror = () => fail('This browser cannot show this file.');
  if (e.size === 0) return { node: h('p.soft', 'The file is empty.'), editable: true };
  if (OFFICE[end]) return OFFICE[end](e);
  if (end === 'svg' && e.size < 5 * MB) {
    // As a picture, an SVG runs no scripts and loads nothing.
    const url = URL.createObjectURL(new Blob([await read(e, 0, e.size)], { type: 'image/svg+xml' }));
    urls.push(url);
    return { ...picture(url, e.name, onerror), editable: true };
  }
  const own = PICTURES.has(end) || FILMS.has(end) || SOUNDS.has(end) || end === 'pdf';
  if (!own) return text(e);
  const { path: src } = await link(e, true);
  if (PICTURES.has(end)) return picture(src, e.name, onerror);
  if (end === 'pdf') return { node: h('iframe', { src, title: e.name }) };
  return { node: h(FILMS.has(end) ? 'video' : 'audio', { src, controls: true, autoplay: true, playsinline: true, onerror }) };
}

// Shows a file, with the others beside it one key away. `belongs(e)` says whose it is; `saved()` is called after a change.
export async function preview(e, siblings, { belongs, saved } = {}) {
  const list = [...siblings], urls = [];
  await dialog(close => {
    const stage = h('div.stage.desk-stage'), title = h('b.cut'), whose = h('span.row.small'), foot = h('div.foot.small.soft'), tools = h('div.row');
    let now;
    const put = async f => {
      now = f;
      title.textContent = f.about ? `${f.name} – ${f.about}` : f.name;
      whose.replaceChildren(...[belongs?.(f)].flat().filter(Boolean));
      tools.replaceChildren();
      foot.textContent = size(f.size);
      stage.replaceChildren();
      const fail = why => now === f && (stage.replaceChildren(h('div.cannot', h('p', why), button('Download', () => download(f), 'main'))), foot.textContent = size(f.size));
      let v;
      try {
        v = await loading(look(f, fail, urls), () => now === f && stage);
      } catch (x) {
        if (x.status === 401) return close();
        return fail(x.status !== undefined ? words(x) : x.message);
      }
      if (now !== f) return;
      stage.replaceChildren(v.node);
      const pic = v.node.querySelector('img');
      if (pic && !pic.complete) loading(new Promise(done => ['load', 'error'].forEach(k => pic.addEventListener(k, done))), () => now === f && stage);
      foot.replaceChildren(...[size(f.size), v.about].filter(Boolean).flatMap((x, i) => i ? [' · ', x] : [x]));
      const may = v.editable && !f.version_id && !f.about && f.size <= MOST_EDIT;
      tools.replaceChildren(...[...(v.tools ?? []), may && button('Edit', async () => {
        const fresh = await edit(f, { saved });
        if (!fresh || now !== f) return;
        const n = list.indexOf(f), next = { ...f, ...fresh };
        if (n >= 0) list[n] = next;
        put(next);
      }, 'main')].filter(Boolean));
    };
    const go = n => { const i = list.indexOf(now) + n; if (list[i]) put(list[i]); };
    put(e);
    return h('div.view.grow', { onkeydown: k => { if (k.target.matches('video, audio, input, .lines *')) return; if (k.key === 'ArrowRight') go(1); if (k.key === 'ArrowLeft') go(-1); } },
      h('header', h('div.grow', title, whose), tools,
        list.length > 1 && button('‹', () => go(-1), 'plain', { 'aria-label': 'Previous' }), list.length > 1 && button('›', () => go(1), 'plain', { 'aria-label': 'Next' }),
        button('Download', () => download(now)), button(icon('close'), () => close(), 'plain', { 'aria-label': 'Close' })), stage, foot);
  }, 'view');
  urls.forEach(u => URL.revokeObjectURL(u));
}

// Changing ------------------------------------------------------------------------

export const canEdit = e => e.type === 'file' && e.size <= MOST_EDIT && !OFFICE[ending(e.name)] && ![PICTURES, FILMS, SOUNDS].some(s => s.has(ending(e.name))) && !of('pdf exe dll msi iso 7z rar gz').has(ending(e.name));

// Changes a text file. Gives the entry as it is afterwards if something was saved.
export async function edit(e, { saved, note } = {}) {
  const base = `folders/${e.folder_id}`;
  // As it is now, because the list can be older than the last change.
  const open = async () => {
    const now = await api('GET', `${base}/entries/${e.entry_id}`);
    return { now, data: now.size <= MOST_EDIT && await read(now, 0, now.size) };
  };
  const start = await attempt(() => loading(open()));
  if (!start) return;
  if (!start.data) return void toast(`Files up to ${size(MOST_EDIT)} can be changed here.`, true);
  let { now } = start, result;
  const was = decode(start.data, false);
  if (!was || was.old) return void toast(was ? 'It is in an old encoding, so it can be shown but not changed here.' : 'It is not a text, so it cannot be changed here.', true);
  const ends = was.text.split('\r\n').length - 1, crlf = ends > (was.text.split('\n').length - 1) / 2;
  await dialog(close => {
    const area = h('textarea.editor', { 'aria-label': `Text of ${now.name}`, spellcheck: 'false', wrap: 'off', autocomplete: 'off' });
    area.value = was.text;
    let good = area.value;
    const dirty = () => area.value !== good;
    const state = h('span.small.soft', { role: 'status' });
    const tell = () => { go.disabled = !dirty(); state.textContent = dirty() ? 'Not saved yet' : result ? 'Saved' : ''; };
    const put = async (path, old) => {
      const text = crlf ? area.value.replace(/\n/g, '\r\n') : area.value, mine = area.value;
      const v = await api('PUT', `${base}/files?path=${enc(path)}${old ? `&base_content=${old}` : ''}`, encode(text, was));
      if (v.status.startsWith('conflict')) toast(`Somebody changed it at the same moment. Both were kept: see ${v.copy?.name ?? v.entry.name}.`, true);
      now = result = v.entry;
      good = mine;
      saved?.();
    };
    const store = async () => {
      if (!dirty() || go.disabled) return;
      go.disabled = true;
      await attempt(async () => {
        const there = await api('GET', `${base}/entries/${now.entry_id}`);
        if (there.deleted_at) {
          if (await confirm('It was deleted in the meantime', `Somebody deleted ${there.name} while you had it open. Save your text as a new file in its place?`, 'Save as a new file', false)) await put(there.path);
          return;
        }
        if (there.content_hash === now.content_hash) return put(there.path, there.content_hash);
        const answer = await dialog(end => [h('h2', 'Somebody else changed it'),
          h('p', `${there.changed_by?.key_label ?? 'Somebody'} saved ${there.name} while you had it open.`),
          h('p.soft', 'Replacing keeps their text under Versions.'),
          h('div.actions', button('Cancel', () => end()), button('Keep both files', () => end('both')), button('Replace theirs', () => end('mine'), 'main'))]);
        if (answer) await put(there.path, answer === 'mine' ? there.content_hash : now.content_hash);
      });
      tell();
    };
    const go = button('Save', store, 'main', { disabled: true });
    const leave = async () => { if (!dirty() || await confirm('Leave without saving?', 'What you changed is lost.', 'Leave')) { removeEventListener('beforeunload', stay); close(); } };
    const stay = x => { if (dirty()) x.preventDefault(); };
    addEventListener('beforeunload', stay);

    // Typed in, so that the browser can undo it.
    const type = t => { area.focus(); if (!document.execCommand('insertText', false, t)) area.setRangeText(t, area.selectionStart, area.selectionEnd, 'end'); tell(); };
    const find = h('input', { type: 'search', placeholder: 'Find', 'aria-label': 'Find' }), by = h('input', { placeholder: 'Replace with', 'aria-label': 'Replace with' });
    const next = () => {
      const all = area.value.toLowerCase(), what = find.value.toLowerCase();
      if (!what) return;
      let i = all.indexOf(what, area.selectionEnd);
      if (i < 0) i = all.indexOf(what);
      if (i < 0) { state.textContent = 'Not found'; return; }
      area.focus();
      area.setSelectionRange(i, i + what.length);
      const lines = area.value.slice(0, i).split('\n').length, tall = parseFloat(getComputedStyle(area).lineHeight);
      if (lines * tall < area.scrollTop + tall || lines * tall > area.scrollTop + area.clientHeight - tall) area.scrollTop = Math.max(0, (lines - 4) * tall);
    };
    const replaceAll = () => {
      if (!find.value) return;
      const parts = area.value.split(find.value);
      if (parts.length > 1) { area.select(); type(parts.join(by.value)); }
      state.textContent = parts.length > 1 ? `Replaced ${count(parts.length - 1, 'time')}` : 'Not found. Replacing tells capital letters apart.';
    };
    find.addEventListener('keydown', k => { if (k.key === 'Enter') { k.preventDefault(); next(); } });
    area.addEventListener('input', tell);
    const keys = k => {
      const ctrl = k.ctrlKey || k.metaKey;
      if (k.key === 'Escape') leave();
      else if (ctrl && k.key.toLowerCase() === 's') store();
      else if (ctrl && k.key.toLowerCase() === 'f') { find.focus(); find.select(); } else if (k.key === 'Tab' && k.target === area && !k.shiftKey && !ctrl) type('\t');
      else return;
      k.preventDefault();
      k.stopPropagation();
    };
    const view = h('div.view.grow', { onkeydown: keys },
      h('header', h('div.grow', h('b.cut', `Edit ${now.name}`), h('div.small.soft', note ?? 'The text before your changes stays under Versions.')), state, go, button(icon('close'), leave, 'plain', { 'aria-label': 'Close' })),
      h('div.row.finder', find, button('Next', next), by, button('Replace all', replaceAll)), area,
      ends > 0 && ends < was.text.split('\n').length - 1 && h('div.foot.small.soft', 'Its lines end in different ways. Saving makes them all the same.'));
    queueMicrotask(() => {
      const d = view.closest('dialog');
      // Closing by the browser's own means asks first too.
      for (const what of ['cancel', 'click']) d.addEventListener(what, x => { if (x.target === d) { x.preventDefault(); x.stopImmediatePropagation(); leave(); } }, true);
      area.focus();
      area.setSelectionRange(0, 0);
    });
    return view;
  }, 'view');
  return result;
}
