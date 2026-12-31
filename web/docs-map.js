/* The docs map: every part of youdaheDB in one drawing. Click a part and the
   view flies into it; a tour walks one write, read or crash across the map.
   The parts themselves, words and drawings, are in docs-parts.js. */
(function(){
'use strict';
const { P, tours, T, B, A, C, F, dot, esc } = window.YdbParts;
const stage = document.getElementById('stage'), tourBox = document.getElementById('tour');
if (!stage) return;
const STATUS = { run: 'Runs today', built: 'Built, not connected yet', wip: 'Being built', plan: 'Planned' };
const calm = matchMedia('(prefers-reduced-motion: reduce)');
const HEADS = `<defs>${['ma', 'mb'].map(i => `<marker id="${i}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="8" markerHeight="8" orient="auto-start-reverse"><path d="M0 0 10 5 0 10z" class="head ${i === 'mb' ? 'bad' : ''}"/></marker>`).join('')}</defs>`;

/* ── where each part sits: x, y, width, height, colour, small picture ── */
const rows = (x, y, n, w, h, g, c) => Array.from({ length: n }, (_, i) => `<rect x="${x + i * (w + g)}" y="${y}" width="${w}" height="${h}" class="b ${c || ''}"/>`).join('');
const spot = (x, y, r, c) => `<circle cx="${x}" cy="${y}" r="${r}" class="b ${c || ''}"/>`;
const line = p => `<polyline points="${p}" class="a"/>`;
const LAYERS = [['Clients', 24, 24, 1130, 162], ['Server', 24, 226, 1130, 162], ['Data models', 24, 428, 1130, 172], ['Engine', 24, 640, 1130, 162], ['Storage', 24, 842, 1130, 420], ['Foundation', 24, 1302, 1552, 112], ['Across machines', 1194, 24, 382, 1238]];
const AT = {
  app: [44, 60, 350, 110, '', (x, y) => `<rect x="${x + 250}" y="${y + 24}" width="78" height="56" class="b"/>` + line(`${x + 250},${y + 36} ${x + 328},${y + 36}`) + rows(x + 258, y + 46, 1, 18, 26, 0, 'mem')],
  clients: [414, 60, 350, 110, '', (x, y) => [0, 1, 2, 3].map(i => rows(x + 262, y + 22 + i * 17, 1, 66 - i * 9, 10, 0, i ? '' : 'hot')).join('')],
  mcp: [784, 60, 350, 110, '', (x, y) => spot(x + 268, y + 54, 13, 'hot') + line(`${x + 281},${y + 54} ${x + 308},${y + 34}`) + line(`${x + 281},${y + 54} ${x + 308},${y + 74}`) + rows(x + 308, y + 25, 1, 18, 18, 0) + rows(x + 308, y + 65, 1, 18, 18, 0)],
  wire: [44, 262, 350, 110, '', (x, y) => rows(x + 214, y + 42, 4, 16, 26, 0) + rows(x + 278, y + 42, 1, 52, 26, 0, 'mem')],
  server: [414, 262, 350, 110, '', (x, y) => [0, 1, 2].map(i => line(`${x + 258},${y + 32 + i * 23} ${x + 300},${y + 32 + i * 23}`)).join('') + rows(x + 300, y + 22, 1, 28, 66, 0, 'hot')],
  login: [784, 262, 350, 110, '', (x, y) => rows(x + 282, y + 48, 1, 44, 34, 0, 'hot') + `<path d="M${x + 291} ${y + 48}v-10a13 13 0 0 1 26 0v10" class="a"/>`],
  docs: [44, 464, 206, 120, '', (x, y) => T(x + 172, y + 98, '{ }', 'h', 'middle')],
  indexes: [265, 464, 206, 120, '', (x, y) => [20, 30, 42].map((w, i) => rows(x + 146, y + 76 + i * 11, 1, w, 6, 0, i === 1 ? 'hot' : '')).join('')],
  sql: [486, 464, 206, 120, '', (x, y) => T(x + 166, y + 98, 'SELECT', 'm', 'middle')],
  graph: [707, 464, 206, 120, '', (x, y) => line(`${x + 146},${y + 98} ${x + 184},${y + 80}`) + spot(x + 144, y + 98, 8, 'hot') + spot(x + 186, y + 79, 8, 'mem')],
  traverse: [928, 464, 206, 120, '', (x, y) => line(`${x + 130},${y + 90} ${x + 156},${y + 78}`) + line(`${x + 130},${y + 90} ${x + 156},${y + 102}`) + line(`${x + 160},${y + 78} ${x + 184},${y + 90}`) + spot(x + 130, y + 90, 6, 'hot') + spot(x + 158, y + 77, 6) + spot(x + 158, y + 103, 6) + spot(x + 186, y + 90, 6, 'mem')],
  commit: [44, 676, 560, 110, '', (x, y) => [0, 1, 2, 3].map(i => rows(x + 330, y + 22 + i * 18, 1, 40, 11, 0) + line(`${x + 370},${y + 27 + i * 18} ${x + 420},${y + 55}`)).join('') + rows(x + 420, y + 38, 1, 110, 34, 0, 'disk')],
  threads: [624, 676, 510, 110, '', (x, y) => [0, 1, 2].map(i => line(`${x + 350},${y + 32 + i * 23} ${x + 470},${y + 32 + i * 23}`)).join('') + rows(x + 392, y + 22, 1, 26, 66, 0, 'hot')],
  wal: [44, 878, 300, 170, 'disk', (x, y) => rows(x + 20, y + 104, 5, 42, 36, 4, 'disk') + rows(x + 250, y + 104, 1, 30, 36, 0, 'hot')],
  memtable: [364, 878, 400, 170, 'mem', (x, y) => [70, 96, 52, 84, 62, 40].map((h, i) => rows(x + 226 + i * 26, y + 146 - h, 1, 20, h, 0, 'mem')).join('')],
  bloom: [784, 878, 350, 170, 'mem', (x, y) => [0, 1].map(r => '0110100101'.split('').map((b, i) => rows(x + 20 + i * 31, y + 92 + r * 32, 1, 25, 24, 0, +b ^ r ? 'mem' : '')).join('')).join('')],
  recovery: [44, 1072, 300, 174, '', (x, y) => `<path d="M${x + 246} ${y + 106}a26 26 0 1 1 -10 -20" class="a" marker-end="url(#ma)"/>`],
  levels: [364, 1072, 400, 174, 'disk', (x, y) => [[4, 38], [7, 24], [12, 15]].map(([n, w], i) => rows(x + 172 + (2 - i) * 0, y + 78 + i * 28, Math.min(n, 12), w, 18, 3, i ? 'disk' : 'hot')).join('')],
  sstable: [784, 1072, 350, 78, 'disk', (x, y) => rows(x + 240, y + 26, 4, 22, 26, 0, 'disk')],
  manifest: [784, 1166, 350, 80, 'disk', (x, y) => [70, 84, 54].map((w, i) => rows(x + 240, y + 20 + i * 15, 1, w, 7, 0, i === 2 ? 'hot' : 'disk')).join('')],
  env: [44, 1338, 1512, 60, '', () => ''],
  pgwire: [1214, 60, 342, 130, '', (x, y) => rows(x + 18, y + 80, 1, 62, 30, 0, 'plan') + T(x + 49, y + 99, 'psql', 'm', 'middle') + `<polyline points="${x + 80},${y + 95} ${x + 238},${y + 95}" class="a plan" marker-end="url(#ma)"/>` + rows(x + 240, y + 80, 1, 84, 30, 0, 'plan')],
  txn: [1214, 214, 342, 130, '', (x, y) => [0, 1, 2].map(i => rows(x + 214 + i * 14, y + 88 - i * 14, 1, 84, 24, 0, 'plan')).join('')],
  ring: [1214, 368, 342, 250, '', (x, y) => `<circle cx="${x + 171}" cy="${y + 158}" r="68" class="ring"/>` + [10, 55, 100, 150, 200, 245, 300].map((d, i) => spot(+(x + 171 + 68 * Math.sin(d * Math.PI / 180)).toFixed(1), +(y + 158 - 68 * Math.cos(d * Math.PI / 180)).toFixed(1), 9, ['hot', 'mem', 'disk'][i % 3])).join('')],
  raft: [1214, 642, 342, 604, '', (x, y) => {
    const node = (nx, ny, t, c) => B(nx, ny, 130, 56, t, '', c) + rows(nx, ny + 66, 5, 22, 20, 5, 'disk');
    return node(x + 106, y + 120, 'Leader', 'hot') + node(x + 20, y + 370, 'Follower') + node(x + 192, y + 370, 'Follower') +
      A(`${x + 140},${y + 218} ${x + 140},${y + 290} ${x + 85},${y + 290} ${x + 85},${y + 364}`) + A(`${x + 202},${y + 218} ${x + 202},${y + 290} ${x + 257},${y + 290} ${x + 257},${y + 364}`) +
      T(x + 171, y + 322, 'the same log', 's', 'middle') + T(x + 171, y + 520, 'Two of three have it?', 's', 'middle') + T(x + 171, y + 540, 'Then it can’t be lost.', 's', 'middle'); }]
};
const order = Object.keys(AT);
const wrap = (s, n) => s.split(' ').reduce((l, w) => { const i = l.length - 1; if ((l[i] + ' ' + w).trim().length <= n) l[i] = (l[i] + ' ' + w).trim(); else l.push(w); return l; }, ['']);

function partSvg(id) {
  const [x, y, w, h, c, art] = AT[id], p = P[id], room = w > 1000 ? 120 : w < 220 ? 24 : c || w > 390 || h > 120 ? 40 : 26;
  const tag = wrap(p.tag, room).map((s, i) => `<text x="${x + 18}" y="${y + 53 + i * 17}" class="g">${esc(s)}</text>`).join('');
  const flat = w > 1000, st = p.status === 'run' ? '' : `<text x="${x + w - 16}" y="${y + 30}" class="st" text-anchor="end">${p.status === 'built' ? 'Not connected yet' : STATUS[p.status]}</text>`;
  return `<g class="part ${c} st-${p.status}" data-id="${id}" tabindex="0" role="button" aria-label="${esc(p.name + '. ' + p.line)}">` +
    `<rect class="hit" x="${x}" y="${y}" width="${w}" height="${h}"/><text x="${x + 18}" y="${y + (flat ? 36 : 31)}" class="n">${esc(flat ? p.name : NAMES[id] || p.name)}</text>` +
    (flat ? `<text x="${x + 420}" y="${y + 36}" class="g">${esc(p.tag)}</text>` : tag) + st + `<g class="art">${art(x, y)}</g></g>`;
}
const NAMES = { levels: 'Levels', login: 'Login' };
const flow = (pts, label, lx, ly) => `<polyline points="${pts}" class="a" marker-end="url(#ma)"/><text x="${lx}" y="${ly}" class="link">${label}</text>`;
/* the arrowheads sit outside the map: hiding the map would hide them everywhere */
document.body.insertAdjacentHTML('beforeend', `<svg width="0" height="0" style="position:absolute" aria-hidden="true">${HEADS}</svg>`);
const map = document.createElement('div');
map.className = 'map';
map.innerHTML = `<svg class="draw" viewBox="0 0 1600 1438" role="group" aria-label="Map of youdaheDB, from clients at the top down to the operating system">` +
  LAYERS.map(([t, x, y, w, h]) => `<rect class="layer" x="${x}" y="${y}" width="${w}" height="${h}"/><text class="layer-t" x="${x + 20}" y="${y + 24}">${t}</text>`).join('') +
  flow('589,186 589,226', 'requests over TCP', 603, 211) + flow('589,388 589,428', 'one call per request', 603, 413) +
  flow('324,600 324,640', 'writes, as all-or-nothing batches', 338, 625) + flow('900,600 900,640', 'reads', 914, 625) +
  flow('194,802 194,842', '1. log it, and fsync', 208, 827) + flow('500,802 500,842', '2. then memory, then OK', 514, 827) + flow('960,802 960,842', 'reads: memory, then files', 974, 827) +
  flow('564,1048 564,1072', 'flush', 576, 1066) + flow('764,1111 784,1111', '', 0, 0) + flow('589,1262 589,1302', 'every file, clock and thread', 603, 1287) +
  order.map(partSvg).join('') + `<circle class="token" r="10" cx="0" cy="0" visibility="hidden"/></svg>`;

const plain = document.createElement('div');
plain.className = 'plain';
plain.innerHTML = [...new Set(order.map(i => P[i].layer))].map(l => `<h3>${l}</h3>` + order.filter(i => P[i].layer === l).map(i => `<button type="button" data-id="${i}"><b>${esc(P[i].name)}</b><span>${esc(P[i].tag)}${P[i].status === 'run' ? '' : ' · ' + STATUS[P[i].status]}</span></button>`).join('')).join('');
const open = document.createElement('section');
open.className = 'open';
stage.append(map, plain, open);
const svg = map.firstChild, token = svg.querySelector('.token');
const boxOf = id => svg.querySelector(`.part[data-id="${id}"]`);
const small = () => getComputedStyle(map).display === 'none';

/* ── opening a part ── */
let now = null;
function detail(id) {
  const p = P[id], i = order.indexOf(id), prev = order[(i + order.length - 1) % order.length], next = order[(i + 1) % order.length];
  return `<div class="crumb"><button class="btn" type="button" data-back>← Whole map</button><span>${esc(p.layer)}</span><span class="sp"></span><span class="pstat ${p.status}">${STATUS[p.status]}</span></div>` +
    `<h2 tabindex="-1">${esc(p.name)}</h2><p class="one">${esc(p.line)}</p>` +
    `<figure><div class="scroll"><svg class="draw" viewBox="0 0 960 ${p.h}" role="img" aria-label="${esc(p.cap)}">${p.draw()}</svg></div><figcaption>${esc(p.cap)}</figcaption></figure>` +
    `<div class="cols"><div><h3>How it works</h3><ol>${p.steps.map(s => `<li>${esc(s)}</li>`).join('')}</ol></div><div><h3>Why it’s like this</h3><p>${esc(p.why)}</p></div>` +
    `<div><h3>Numbers</h3><dl>${p.nums.map(([k, v]) => `<dt>${esc(k)}</dt><dd>${esc(v)}</dd>`).join('')}</dl><h3>Read the code</h3><div class="links">${p.links.map(([t, u]) => `<a href="${u}" target="_blank" rel="noopener">${esc(t)}</a>`).join('')}</div></div></div>` +
    `<div class="on"><button class="btn" type="button" data-id="${prev}">← ${esc(P[prev].name)}</button><button class="btn" type="button" data-id="${next}">${esc(P[next].name)} →</button></div>`;
}
/* the transform that brings a part to the middle of what's on screen */
function towards(id) {
  if (small()) return '';
  const s = stage.getBoundingClientRect(), k = s.width / 1600, [x, y, w, h] = AT[id];
  const z = Math.min(3.2, 900 / w, 560 / h), top = Math.max(0, 56 - s.top), mid = top + (innerHeight - 56) / 2;
  return `translate(${s.width / 2 - (x + w / 2) * k * z}px,${mid - (y + h / 2) * k * z}px) scale(${z})`;
}
function toStage() {
  const y = stage.getBoundingClientRect().top + scrollY - 72;
  scrollTo({ top: y, behavior: 'instant' });
}
let away = 0;
function show(id, opts) {
  if (id && !P[id]) id = null;
  if (id === now) return;
  const was = now; now = id;
  if (id) {
    if (!was) away = scrollY;
    if (!was) { map.style.transform = 'none'; map.getBoundingClientRect(); map.style.transform = towards(id); }
    open.innerHTML = detail(id);
    if (was && !calm.matches) open.animate([{ opacity: 0, transform: 'translateY(10px)' }, { opacity: 1, transform: 'none' }], { duration: 260, easing: 'ease-out' });
    stage.classList.add('is-open');
    toStage();
    open.querySelector('h2').focus({ preventScroll: true });
    document.title = P[id].name + ' — youdaheDB docs';
  } else {
    if (was) { map.style.transition = 'none'; map.style.transform = towards(was); map.getBoundingClientRect(); map.style.transition = ''; }
    stage.classList.remove('is-open');
    map.style.transform = 'none';
    document.title = 'Docs — youdaheDB';
    scrollTo({ top: away, behavior: 'instant' });
    const b = small() ? plain.querySelector(`[data-id="${was}"]`) : boxOf(was);
    if (b) b.focus({ preventScroll: true });
  }
  if (!opts || !opts.quiet) history.pushState(null, '', id ? '#map-' + id : location.pathname + location.search);
}
stage.addEventListener('click', e => {
  if (e.target.closest('[data-back]')) return show(null);
  const b = e.target.closest('[data-id]');
  if (b) { endTour(); show(b.dataset.id); }
});
stage.addEventListener('keydown', e => {
  const b = e.target.closest('.part');
  if (b && (e.key === 'Enter' || e.key === ' ')) { e.preventDefault(); endTour(); show(b.dataset.id); }
});
addEventListener('keydown', e => {
  if (e.metaKey || e.ctrlKey || e.altKey || /^(INPUT|TEXTAREA|SELECT)$/.test(e.target.tagName) || document.querySelector('.pal.on')) return;
  if (tour) {
    if (e.key === 'Escape') endTour(); else if (e.key === 'ArrowRight') step(1); else if (e.key === 'ArrowLeft') step(-1); else return;
    return e.preventDefault();
  }
  if (!now) return;
  const i = order.indexOf(now), n = order.length;
  if (e.key === 'Escape') show(null); else if (e.key === 'ArrowRight') show(order[(i + 1) % n]); else if (e.key === 'ArrowLeft') show(order[(i + n - 1) % n]); else return;
  e.preventDefault();
});
const fromHash = () => { const m = /^#map-(\w+)$/.exec(location.hash); return m ? m[1] : null; };
addEventListener('popstate', () => { endTour(); show(fromHash(), { quiet: true }); });
document.addEventListener('click', e => { const a = e.target.closest('a[href^="#map-"]'); if (a) { e.preventDefault(); show(a.hash.slice(5)); } });

/* ── tours ── */
let tour = null, at = 0;
const centre = id => { const [x, y, w, h] = AT[id]; return [x + w / 2, y + h / 2]; };
let moving = 0;
function move(from, to) {
  cancelAnimationFrame(moving);
  const [ax, ay] = centre(from), [bx, by] = centre(to), t0 = performance.now(), ms = calm.matches || from === to ? 0 : 620;
  token.setAttribute('visibility', 'visible');
  const frame = t => {
    const k = ms ? Math.min(1, Math.max(0, (t - t0) / ms)) : 1, e = k < .5 ? 2 * k * k : 1 - Math.pow(-2 * k + 2, 2) / 2;
    token.setAttribute('cx', ax + (bx - ax) * e); token.setAttribute('cy', ay + (by - ay) * e);
    if (k < 1) moving = requestAnimationFrame(frame);
  };
  frame(t0);
}
function paint(from) {
  const [id, words] = tour.steps[at], done = tour.steps.slice(0, at).map(s => s[0]);
  stage.querySelectorAll('[data-id]').forEach(b => { b.classList.toggle('now', b.dataset.id === id); b.classList.toggle('seen', done.includes(b.dataset.id)); });
  move(from || id, id);
  const el = small() ? plain.querySelector(`[data-id="${id}"]`) : boxOf(id), r = el.getBoundingClientRect();
  if (r.top < 70 || r.bottom > innerHeight - 170) scrollBy({ top: r.top + r.height / 2 - (innerHeight - 110) / 2, behavior: calm.matches ? 'instant' : 'smooth' });
  tourBox.innerHTML = `<div aria-live="polite"><span class="w">${esc(tour.name)} · ${at + 1} of ${tour.steps.length} · ${esc(P[id].name)}</span><p>${esc(words)}</p></div>` +
    `<div class="c"><button class="btn" data-t="look">Look inside</button><button class="btn" data-t="prev" ${at ? '' : 'disabled'}>Back</button><button class="btn primary" data-t="next">${at + 1 < tour.steps.length ? 'Next' : 'Done'}</button><button class="btn" data-t="end" aria-label="End the tour">✕</button></div>`;
}
function startTour(id) {
  if (now) show(null);
  tour = tours.find(t => t.id === id); at = 0;
  map.classList.add('touring'); tourBox.hidden = false; paint();
}
function step(d) {
  if (at + d < 0) return;
  if (at + d >= tour.steps.length) return endTour();
  const from = tour.steps[at][0]; at += d; paint(from);
}
function endTour() {
  if (!tour) return;
  tour = null; cancelAnimationFrame(moving);
  map.classList.remove('touring'); tourBox.hidden = true; token.setAttribute('visibility', 'hidden');
  stage.querySelectorAll('.now,.seen').forEach(b => b.classList.remove('now', 'seen'));
}
tourBox.addEventListener('click', e => {
  const b = e.target.closest('[data-t]');
  if (!b) return;
  const t = b.dataset.t;
  if (t === 'look') { const id = tour.steps[at][0]; endTour(); return show(id); }
  if (t === 'end') return endTour();
  step(t === 'next' ? 1 : -1);
  const again = tourBox.querySelector(`[data-t="${t}"]`);
  if (tour && again && !again.disabled) again.focus();
});
const list = document.getElementById('tours');
list.innerHTML = tours.map(t => `<button class="btn" type="button" data-tour="${t.id}">${esc(t.name)}</button>`).join('');
list.addEventListener('click', e => { const b = e.target.closest('[data-tour]'); if (b) startTour(b.dataset.tour); });

const first = fromHash();
if (first) show(first, { quiet: true });
})();
