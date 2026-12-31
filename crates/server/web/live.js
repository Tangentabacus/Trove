// What goes on right now: how hard the server works, who is connected, who uses it the most, and what is wrong.
import * as lib from '/lib.js';
import { health } from '/admin.js';
const { api, h, add, icon, sign, button, size, count, ago, words } = lib;

const speed = n => n < 1000 ? '0 B/s' : `${size(n)}/s`;
const percent = n => n === null || n === undefined ? '–' : `${Math.round(n)} %`;
const clock = new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit' });
const weekday = new Intl.DateTimeFormat(undefined, { weekday: 'short', day: 'numeric', month: 'short' });
const who = k => h('b', k.label);
const svg = (tag, props, ...inside) => {
  const e = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [k, v] of Object.entries(props)) e.setAttribute(k, v);
  e.append(...inside);
  return e;
};
// Several choices of which one holds.
function choice(label, all, now, pick) {
  const b = h('div.choices', { role: 'group', 'aria-label': label }, all.map(([v, t]) => button(t, e => {
    for (const x of b.children) x.setAttribute('aria-pressed', x === e.currentTarget);
    pick(v);
  }, '', { 'aria-pressed': String(v === now) })));
  return b;
}

// The next number that is easy to read, for the top of a scale.
function round(n, base) {
  let step = base;
  while (step < n) for (const f of [2, 2.5, 2]) { if (step >= n) break; step *= f; }
  return step;
}

// Lines over time that share one scale. `draw(points)` shows new ones; each point has `at` and the lines' values.
function chart(title, lines, show, { top, least = 1 } = {}) {
  const H = 150, L = 62, B = 20;
  const box = h('div.plot', { tabindex: '0', role: 'img' }), tip = h('div.tip', { hidden: true });
  let points = [], W = 600, max = top, at = null, x = () => 0;
  const y = v => 6 + (H - B - 6) * (1 - Math.min(v, max) / max);
  const hover = svg('g', { class: 'hover' });
  const point = i => {
    at = i;
    hover.replaceChildren();
    tip.hidden = i === null || !points[i];
    if (tip.hidden) return;
    const p = points[i], px = x(p);
    hover.append(svg('line', { x1: px, x2: px, y1: 6, y2: H - B }), ...lines.filter(l => l.of(p) !== null).map(l => svg('circle', { cx: px, cy: y(l.of(p)), r: 4, class: l.cls })));
    tip.replaceChildren(h('div.small.soft', clock.format(new Date(p.at))), ...lines.map(l => h('div.row', h(`i.key.${l.cls}`), h('b', l.of(p) === null ? '–' : show(l.of(p))), h('span.small.soft', l.name))));
    tip.style.left = `${Math.max(0, Math.min(px + 12, W - tip.offsetWidth))}px`;
    if (px + 12 + tip.offsetWidth > W) tip.style.left = `${Math.max(0, px - 12 - tip.offsetWidth)}px`;
  };
  const near = e => {
    const px = e.clientX - box.getBoundingClientRect().left;
    let best = null;
    points.forEach((p, i) => { if (best === null || Math.abs(x(p) - px) < Math.abs(x(points[best]) - px)) best = i; });
    point(best);
  };
  box.addEventListener('pointermove', near);
  box.addEventListener('pointerleave', () => point(null));
  box.addEventListener('blur', () => point(null));
  box.addEventListener('focus', () => at ?? point(points.length - 1));
  box.addEventListener('keydown', e => {
    const by = { ArrowLeft: -1, ArrowRight: 1 }[e.key];
    if (!by) return;
    e.preventDefault();
    point(Math.max(0, Math.min(points.length - 1, (at ?? points.length) + by)));
  });
  let span = 3600e3;
  const render = () => {
    W = box.clientWidth || W;
    const end = points.length ? new Date(points.at(-1).at).getTime() : Date.now(), start = end - span;
    x = p => L + (W - L - 8) * (new Date(p.at) - start) / span;
    max = top ?? round(Math.max(least, ...points.flatMap(p => lines.map(l => l.of(p) ?? 0))), least);
    const s = svg('svg', { width: W, height: H, 'aria-hidden': 'true' });
    for (const v of [0, max / 2, max]) {
      s.append(svg('line', { class: 'grid', x1: L, x2: W - 8, y1: y(v), y2: y(v) }), svg('text', { x: L - 8, y: y(v) + 4, 'text-anchor': 'end' }, show(v)));
    }
    const some = W < 480 ? 2 : 4;
    for (let i = 0; i <= some; i++) {
      const t = start + span * i / some;
      s.append(svg('text', { x: L + (W - L - 8) * i / some, y: H - 4, 'text-anchor': i === 0 ? 'start' : i === some ? 'end' : 'middle' }, clock.format(t)));
    }
    // A gap, such as a restart, stays a gap.
    const gap = span / 24;
    for (const l of lines) {
      let d = '', last = null;
      for (const p of points) {
        const v = l.of(p), t = new Date(p.at).getTime();
        if (v === null || t < start) { last = null; continue; }
        d += `${last !== null && t - last < gap ? 'L' : 'M'}${x(p).toFixed(1)} ${y(v).toFixed(1)}`;
        last = t;
      }
      if (d) s.append(svg('path', { class: `line ${l.cls}`, d }));
    }
    s.append(hover);
    box.replaceChildren(s, tip);
    const last = points.at(-1);
    box.setAttribute('aria-label', `${title}. ${last ? lines.map(l => `${l.name}: ${l.of(last) === null ? 'unknown' : show(l.of(last))}`).join(', ') : 'Nothing measured yet'}. Use the arrow keys for earlier times.`);
    if (at !== null) point(Math.min(at, points.length - 1));
  };
  new ResizeObserver(() => { if (box.clientWidth !== W) render(); }).observe(box);
  const e = h('div.card', h('div.row.between', h('h2', title), h('div.row.small', lines.map(l => h('span.row.legend', h(`i.key.${l.cls}`), l.name)))), box);
  return { e, draw(p, ms) { points = p; span = ms; render(); } };
}

const now = d => {
  const out = [];
  if (d.upload >= 1000) out.push(h('span.tag.good', `uploads ${speed(d.upload)}`));
  if (d.download >= 1000) out.push(h('span.tag.good', `downloads ${speed(d.download)}`));
  if (d.stopped.length) out.push(h('span.tag.bad', `has stopped syncing ${d.stopped.join(', ')}`));
  if (d.issues) out.push(h('span.tag.warn', `${count(d.issues, 'item')} cannot sync`));
  if (d.pending) out.push(h('span.tag', `${count(d.pending, 'change')} to go`));
  return out.length ? out : [h('span.small.soft', d.kind === 'sync' ? 'Up to date' : d.kind === 'browser' ? 'Has the web page open' : 'A program that uses this key')];
};

export async function liveView(main, me) {
  document.title = 'Live – Trove';
  let hour = [], day = [], range = 'now', keys = new Map(), latest;
  const label = d => {
    const k = keys.get(d.key_id) ?? { key_id: d.key_id, label: d.key_label };
    return lib.person ? lib.person(k) : who(k);
  };

  const verdict = h('div', { role: 'status' }), tiles = h('div.cards.tiles'), people = h('div.card'), usage = h('div.card'), trouble = h('div'), news = h('div.card');
  const traffic = chart('Files on the move', [{ name: 'Uploads', cls: 'one', of: p => p.upload }, { name: 'Downloads', cls: 'two', of: p => p.download }], speed, { least: 1e5 });
  const work = chart('How hard the server works', [{ name: 'Processor', cls: 'one', of: p => p.cpu }, { name: 'Memory', cls: 'two', of: p => p.memory }, { name: 'Busiest disk', cls: 'three', of: p => p.disk }], percent, { top: 100 });
  const draw = () => {
    const p = range === 'day' ? day : range === 'hour' ? hour : hour.slice(-120), ms = { now: 600e3, hour: 3600e3, day: 86400e3 }[range];
    traffic.draw(p, ms);
    work.draw(p, ms);
  };

  const tile = (name, value, more, full) => h('div.card', h('div.small.soft', name), h('div.big', full && [sign('attention'), ' '], value), more && h('div.small.soft', more));
  const show = v => {
    const s = v.now ?? {}, full = new Set(v.strains.map(x => x.kind)), sync = v.devices.filter(d => d.kind === 'sync');
    verdict.replaceChildren(v.strains.length
      ? h('div.note.warn.said', sign('attention'), h('div.grow', h('p', h('b', v.summary), v.since && h('span.small.soft', ` Since ${clock.format(new Date(v.since))}.`)), v.strains.map(x => h('p', h('b', `${x.title}. `), x.text)), v.doing.map(t => h('p.small', t))))
      : h('div.note.said', sign('ok'), h('div.grow', h('p', h('b', v.summary)), v.doing.map(t => h('p.small', t)))));
    tiles.replaceChildren(...[
      tile('Uploads', speed(s.upload ?? 0), 'to the server now'),
      tile('Downloads', speed(s.download ?? 0), 'from the server now'),
      tile('Connected', String(new Set(v.devices.map(d => d.key_id)).size), sync.length ? count(sync.length, 'computer') : 'no computer'),
      tile('Processor', percent(s.cpu), s.own_cpu !== null && s.own_cpu !== undefined ? `Trove uses ${percent(s.own_cpu)}` : count(v.machine.cores, 'core'), full.has('processor')),
      tile('Memory', percent(s.memory), v.machine.own_memory_bytes && `Trove uses ${size(v.machine.own_memory_bytes)}`, full.has('memory')),
      tile('Busiest disk', percent(s.disk), s.disk === null || s.disk === undefined ? 'cannot be seen from here' : `${s.disk_name}; all disks: ${speed(s.disk_read + s.disk_write)}`, full.has('disk')),
      s.network && tile('Network', speed(s.network[0] + s.network[1]), s.link === null ? 'by all programs' : `${percent(s.link)} of what the port can do`, full.has('network')),
      tile('Answers', `${s.answer_ms < 10 ? (s.answer_ms ?? 0).toFixed(1) : Math.round(s.answer_ms)} ms`, `${s.requests < 10 ? (s.requests ?? 0).toFixed(1) : Math.round(s.requests)} requests a second`, full.has('database') || full.has('connections') || full.has('queue')),
    ].filter(Boolean));
    const by = Map.groupBy ? Map.groupBy(v.devices, d => d.key_id) : v.devices.reduce((m, d) => m.set(d.key_id, [...m.get(d.key_id) ?? [], d]), new Map());
    // Whoever moves the most comes first, and then those with trouble.
    const weight = list => list.reduce((n, d) => n + d.upload + d.download + (d.stopped.length + d.issues ? 1 : 0), 0);
    people.replaceChildren(h('h2', 'Connected now'), ...(v.devices.length ? [...by.values()].sort((a, b) => weight(b) - weight(a)).map(list => h('div.connected', h('div', label(list[0])), h('div', list.map(d => h('div.row', icon(d.kind === 'sync' ? 'laptop' : d.kind === 'browser' ? 'list' : 'key'), h('span', d.name), now(d)))))) : [h('p.soft', 'Nobody has been here in the last two minutes.')]));
  };

  let hours = 24;
  const used = async quiet => {
    const mine = hours, v = await api('GET', `usage?hours=${mine}`, undefined, { quiet });
    if (mine !== hours) return;
    const most = Math.max(1, ...v.items.map(i => i.upload_bytes + i.download_bytes)), late = new Date(v.counted_since) - (Date.now() - hours * 3600e3) > 2 * 3600e3;
    const bar = i => {
      const parts = [['one', i.upload_bytes], ['two', i.download_bytes]].filter(([, n]) => n).map(([cls, n]) => { const p = h(`i.${cls}`); p.style.width = `${100 * n / most}%`; return p; });
      return h('div.use', { 'aria-hidden': 'true' }, parts);
    };
    list.replaceChildren(v.items.length ? h('table.used', h('tr', h('th', ''), h('th.wide', ''), h('th.num', h('i.key.one'), ' Uploaded'), h('th.num', h('i.key.two'), ' Downloaded'), h('th.num.many', 'Files changed')),
      v.items.map(i => h('tr', h('td', i.server ? h('span', 'The server itself', h('span.hint', 'Files that were changed on its disk')) : label(i)), h('td.wide', bar(i)), h('td.num', size(i.upload_bytes)), h('td.num', size(i.download_bytes)), h('td.num.many', i.changes.toLocaleString()))),
      v.items.length > 1 && h('tr', h('td', h('b', 'Together')), h('td.wide'), h('td.num', size(v.total.upload_bytes)), h('td.num', size(v.total.download_bytes)), h('td.num.many', v.total.changes.toLocaleString())))
      : h('p.soft', 'Nothing was moved in this time.'), late ? h('p.small.soft', `Counted since ${hours > 48 ? weekday.format(new Date(v.counted_since)) : clock.format(new Date(v.counted_since))}.`) : '');
  };
  const list = h('div');
  usage.append(h('div.row.between', h('h2', 'Who uses it the most'), choice('Time', [[24, '24 hours'], [168, '7 days'], [720, '30 days']], hours, v => { hours = v; lib.attempt(() => used()); })), list);

  // What needs somebody, in the same words as on the Overview.
  const issues = async () => {
    const { notes, held } = await health(me);
    const n = notes.length + held.length;
    trouble.replaceChildren(h('div.card.trouble', h('h2', 'Needs attention'), n ? [notes.map(([c, t]) => h(`div.note.said${c ? '.' + c : ''}`, sign('attention'), h('div.grow', t))), held.length > 0 && h('p', h('a', { href: '#/server' }, `${count(held.length, 'mass change')} ${held.length === 1 ? 'waits' : 'wait'} for your answer`))] : h('div.row', sign('ok'), 'No computer and no folder has a problem.')));
  };
  const recent = async quiet => {
    const { items } = await api('GET', 'events?type=file.*&limit=8', undefined, { quiet });
    if (items[0]?.id === latest) return;
    latest = items[0]?.id;
    news.replaceChildren(h('div.row.between', h('h2', 'Latest changes'), h('a', { href: '#/activity' }, 'All activity')), ...(items.length ? items.map(e => h('div.row.latest', h('span.grow', e.message), h('span.small.soft', ago(e.at)))) : [h('p.soft', 'Nothing has changed yet.')]));
  };

  const first = await api('GET', 'load?history=hour');
  keys = new Map((await lib.all('keys').catch(() => [])).map(k => [k.key_id, k]));
  hour = first.history;
  add(main, h('div.head', h('h1.grow', 'Live'), h('span.small.soft', 'Renewed every few seconds')), verdict, tiles, trouble,
    h('div.row.end.ranges', choice('Time of the charts', [['now', '10 minutes'], ['hour', '1 hour'], ['day', '24 hours']], range, async v => {
      range = v;
      if (v === 'day') await lib.attempt(async () => { day = (await api('GET', 'load?history=day')).history; });
      draw();
    })), h('div.pair', traffic.e, work.e), people, usage, news);
  show(first);
  draw();
  await Promise.all([used(), issues(), recent()]);

  // Goes on for as long as the page is open, and rests while nobody can see it. `quiet` says that nobody asked,
  // so that an open page does not count as somebody at work.
  (async () => {
    for (let n = 1; main.isConnected; n++) {
      await lib.wait(first.every_seconds * 1000);
      if (!main.isConnected) return;
      if (document.hidden) { n = 0; continue; }
      try {
        // After a pause there is a hole to fill.
        const hole = !hour.length || Date.now() - new Date(hour.at(-1).at) > 20000;
        const v = await api('GET', `load${hole ? '?history=hour' : ''}`, undefined, { tries: 1, quiet: true });
        if (hole) hour = v.history;
        else if (v.now && v.now.at !== hour.at(-1).at) hour = [...hour.slice(-719), v.now];
        show(v);
        if (n % 60 === 0 && range === 'day') day = (await api('GET', 'load?history=day', undefined, { quiet: true })).history;
        draw();
        if (n % 6 === 0) await Promise.all([used(true), issues(), recent(true)]);
      } catch (e) {
        if (!e.code && e.name !== 'AbortError') console.error(e);
        verdict.replaceChildren(h('div.note.warn.said', sign('attention'), h('div.grow', `These figures are old. ${words(e)}`)));
      }
    }
  })();
}
