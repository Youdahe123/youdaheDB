/* The docs map. It opens as the logo; the three slabs come apart into the
   layers of the database, with what runs on it on top. Each part is a small
   model of what it does, and a simulated engine keeps them moving: writes go
   to the log and then to memory, memory fills and becomes a file, files merge.
   The words and the drawings of the parts are in docs-parts.js. */
(function(){
'use strict';
const { P: PARTS, jobs, tours, esc } = window.YdbParts, P = { ...jobs, ...PARTS };
const stage = document.getElementById('stage'), tourBox = document.getElementById('tour');
if (!stage) return;
const STATUS = { run: 'Runs today', built: 'Built, not connected yet', wip: 'Being built', plan: 'Planned', next: 'Built, in the next release', example: 'Example you can run', tested: 'Runs on every change' };
const quiet = s => s === 'run' || s === 'example' || s === 'tested';
const calm = matchMedia('(prefers-reduced-motion: reduce)');
const HEADS = `<defs>${['ma', 'mb'].map(i => `<marker id="${i}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="8" markerHeight="8" orient="auto-start-reverse"><path d="M0 0 10 5 0 10z" class="head ${i === 'mb' ? 'bad' : ''}"/></marker>`).join('')}</defs>`;

/* ── the world: x right, y up, z towards you ── */
const GAP = 150, level = i => (3 - i) * GAP;
/* name, centre x, height, width, depth, and the logo slab it unfolds from */
const PLANES = [['What runs on it', 0, level(0), 1060, 230, 0], ['Clients', 0, level(1), 1060, 230, 0], ['Server', 0, level(2), 1060, 230, 1], ['Data models', 0, level(3), 1060, 230, 1],
  ['Engine', 0, level(4), 1060, 230, 1], ['Storage', 0, level(5), 1060, 250, 2], ['Foundation', 0, level(6), 1060, 190, 2], ['Across machines', 800, level(3.6), 390, 360, -1]];
const FAR = 7, LEAD = [0, 3, 5];
/* part: plane, x and z from its centre, colour */
const AT = {
  bench: [0, -440, 0, 'w'],
  crash: [0, -265, 0, 'w'],
  desk: [0, -90, 0, 'w'],
  friends: [0, 85, 0, 'w'],
  backend: [0, 260, 0, 'w'],
  agent: [0, 435, 0, 'w'],
  app: [1, -20, 0, 'w'],
  clients: [1, 210, 0, 'w'],
  mcp: [1, 430, 0, 'w'],
  login: [2, -330, 0, 'w'],
  server: [2, -60, 0, 'w'],
  wire: [2, 210, 0, 'w'],
  docs: [3, -420, 10, 'w'],
  indexes: [3, -215, -20, 'w'],
  sql: [3, -10, 10, 'w'],
  graph: [3, 200, -20, 'w'],
  traverse: [3, 410, 10, 'w'],
  commit: [4, -250, 0, 'w'],
  threads: [4, 230, 0, 'w'],
  wal: [5, -430, 20, 'disk'],
  memtable: [5, -230, -30, 'mem'],
  levels: [5, -45, 25, 'disk'],
  sstable: [5, 165, -45, 'disk'],
  bloom: [5, 305, 35, 'mem'],
  manifest: [5, 440, -30, 'disk'],
  recovery: [6, -390, 0, 'w'],
  backup: [6, -160, 0, 'disk'],
  env: [6, 235, 0, 'w'],
  pgwire: [7, -95, -85, 'plan'],
  txn: [7, 95, -85, 'plan'],
  ring: [7, -95, 80, 'plan'],
  raft: [7, 95, 80, 'wip']
};
/* who calls whom. "plan" edges aren't connected in the code yet. */
const EDGES = [['desk', 'app'], ['friends', 'app'], ['backend', 'clients'], ['agent', 'mcp'], ['bench', 'commit'], ['bench', 'threads'], ['crash', 'commit'], ['crash', 'recovery'],
  ['app', 'wire'], ['clients', 'wire'], ['mcp', 'wire'], ['wire', 'server'], ['login', 'server'],
  ['server', 'docs'], ['server', 'indexes'], ['server', 'sql'], ['server', 'graph'], ['server', 'traverse'],
  ['docs', 'indexes'], ['sql', 'docs'], ['traverse', 'graph'],
  ['docs', 'commit'], ['indexes', 'commit'], ['graph', 'commit'], ['docs', 'threads'], ['indexes', 'threads'], ['graph', 'threads'],
  ['commit', 'wal'], ['commit', 'memtable'], ['threads', 'memtable'], ['threads', 'levels'],
  ['memtable', 'levels'], ['levels', 'bloom'], ['levels', 'sstable'], ['levels', 'manifest'],
  ['wal', 'recovery'], ['manifest', 'recovery'], ['levels', 'backup'], ['backup', 'env'], ['wal', 'env'], ['sstable', 'env'], ['manifest', 'env'],
  ['pgwire', 'sql', 'plan'], ['txn', 'commit', 'plan'], ['ring', 'raft', 'plan'], ['raft', 'commit', 'plan']];
/* the requests that cross the map, in turn, by the route each one takes */
const REQUESTS = [
  ['write', 'backend clients wire server docs commit', 'upsert people/ada'],
  ['write', 'friends app wire server graph commit', 'ada knows bob'],
  ['read', 'agent mcp wire server traverse graph threads levels', 'traverse from ada'],
  ['write', 'bench commit', 'put'], ['write', 'crash commit', 'put, then kill -9'],
  ['read', 'desk app wire server docs threads memtable', 'get people/ada'],
  ['write', 'bench commit', 'put'], ['write', 'desk app wire server docs commit', 'save a document'],
  ['read', 'backend clients wire server sql docs threads levels', 'SELECT name, age'],
  ['write', 'crash commit', 'put, then kill -9']].map(([kind, path, say]) => ({ kind, path: path.split(' '), say }));

/* ── the models. A block is [x, z, y, width, depth, height, colour] ── */
const row = (n, f) => Array.from({ length: n }, (_, i) => f(i));
const MODEL = {
  bench: () => row(5, i => [-28 + i * 14, 0, 0, 9, 14, [10, 17, 24, 33, 44][i]]),
  crash: () => [[-20, 0, 0, 22, 26, 26], [6, 0, 0, 14, 26, 16], [24, 6, 0, 8, 12, 6]],
  desk: () => [[0, 0, 0, 58, 40, 3], [-13, -6, 3, 22, 18, 9], [14, -6, 3, 22, 18, 15]],
  friends: () => [[-24, 8, 0, 14, 14, 14], [22, 12, 0, 14, 14, 14], [2, -16, 0, 14, 14, 26], [-11, -4, 5, 24, 3, 3], [12, -3, 5, 20, 3, 3]],
  backend: () => [[0, 0, 0, 58, 36, 6], [0, 0, 9, 58, 36, 6], [0, 0, 18, 58, 36, 6]],
  agent: () => [[0, 0, 0, 34, 34, 28], [0, 0, 32, 20, 20, 6]],
  app: () => [[0, 10, 0, 66, 34, 3], [0, -9, 3, 66, 4, 38]],
  clients: () => [[-24, 0, 0, 18, 26, 30], [0, 0, 0, 18, 26, 22], [24, 0, 0, 18, 26, 14]],
  mcp: () => [[-20, 0, 0, 22, 30, 22], [20, 0, 0, 22, 30, 22], [0, 0, 8, 18, 6, 5]],
  login: () => [[0, 0, 0, 36, 24, 24], [-11, 0, 24, 5, 6, 14], [11, 0, 24, 5, 6, 14], [0, 0, 38, 27, 6, 5]],
  server: () => row(4, i => [0, 0, i * 11, 62, 36, 8]),
  wire: () => [[-34, 0, 0, 11, 20, 14], [-21, 0, 0, 11, 20, 14], [-8, 0, 0, 11, 20, 14], [21, 0, 0, 42, 20, 14]],
  docs: () => row(4, i => [i * 4 - 6, i * -4 + 4, i * 7, 44, 32, 3]),
  indexes: () => row(5, i => [-26 + i * 13, 0, 0, 11, 24, 8 + i * 6]),
  sql: () => [...row(9, i => [(i % 3 - 1) * 21, (1 - (i / 3 | 0)) * -14, 0, 19, 12, i < 3 ? 13 : 5])],
  graph: () => [[-28, 0, 0, 15, 15, 15], [4, -18, 0, 15, 15, 15], [28, 6, 0, 15, 15, 15], [0, 20, 0, 15, 15, 15], [-12, -9, 6, 20, 3, 3], [-13, 11, 6, 18, 3, 3], [17, -6, 6, 16, 3, 3]],
  traverse: () => [[-30, 0, 0, 17, 22, 32], [-10, 0, 0, 17, 22, 23], [10, 0, 0, 17, 22, 14], [30, 0, 0, 17, 22, 6]],
  commit: () => [...row(4, i => [-32, -24 + i * 16, 0, 16, 9, 9]), [16, 0, 0, 44, 52, 13]],
  threads: () => [...row(3, i => [0, -20 + i * 20, 0, 74, 5, 5]), [0, 0, 0, 13, 58, 26]],
  wal: () => row(7, i => [-45 + i * 15, 0, 0, 13, 26, i < sim.log ? 15 : 2]),
  memtable: () => row(8, i => [-42 + i * 12, 0, 0, 9, 24, i < sim.mem ? [30, 18, 38, 24, 33, 14, 27, 21][i] : 2]),
  levels: () => [...row(8, i => [-42 + i * 12, -26, 0, 10, 14, 8]), ...row(6, i => [-37 + i * 15, -4, 0, 13, 14, i < sim.l1 ? 8 : 1.5]), ...row(4, i => [-30 + i * 20, 20, 0, 17, 14, i < sim.l0 ? 8 : 1.5])],
  sstable: () => [...row(4, i => [-29 + i * 13, 0, 0, 12, 24, 12]), [21, 0, 0, 8, 24, 20], [31, 0, 0, 8, 24, 20]],
  bloom: () => row(15, i => [(i % 5 - 2) * 13, ((i / 5 | 0) - 1) * 13, 0, 11, 11, [1, 0, 1, 1, 0, 0, 1, 0, 0, 1, 1, 1, 0, 1, 0][i] ? 11 : 2]),
  manifest: () => row(4, i => [0, 0, i * 7, 42 - i * 5, 28, 4]),
  recovery: () => [[-22, 0, 0, 16, 26, 8], [0, 0, 0, 16, 26, 18], [22, 0, 0, 16, 26, 30]],
  backup: () => [...row(3, i => [-24, 0, i * 8, 26, 24, 5]), [22, 0, 0, 38, 34, 3], ...row(3, i => [22, 0, 4 + i * 8, 26, 24, 5])],
  env: () => [[0, 0, 0, 130, 46, 5], [-42, 0, 5, 32, 28, 9], [0, 0, 5, 32, 28, 9], [42, 0, 5, 32, 28, 9]],
  pgwire: () => [[-16, 0, 0, 24, 28, 18], [16, 0, 0, 24, 28, 18]],
  txn: () => row(3, i => [i * 9 - 9, i * -7 + 6, i * 9, 38, 26, 5]),
  ring: () => row(8, i => [Math.cos(i * .785) * 27, Math.sin(i * .785) * 27, 0, 11, 11, 10]),
  raft: () => [[0, -16, 0, 26, 22, 34], [-24, 16, 0, 22, 20, 20], [24, 16, 0, 22, 20, 20]]
};

const order = Object.keys(AT);
const near = id => EDGES.filter(e => e[0] === id || e[1] === id).map(e => e[0] === id ? e[1] : e[0]);
const clamp = (v, a = 0, b = 1) => Math.max(a, Math.min(b, v)), mix = (a, b, k) => a + (b - a) * k, ease = k => k < .5 ? 4 * k * k * k : 1 - Math.pow(-2 * k + 2, 3) / 2;

/* ── folding: 0 is the logo, 1 is the whole map ── */
const calmNow = calm.matches;
let fold = calmNow ? 1 : 0, foldTo = calmNow ? 1 : 0;
const SHAPE = PLANES.map(() => [0, 0, 0, 0, 0]);  /* x, y, width, depth, how far open */
const pos = {};
function unfold() {
  PLANES.forEach(([, x, y, w, d, slab], i) => {
    const o = SHAPE[i], k = i === FAR ? ease(clamp((fold - .55) / .45)) : ease(clamp(fold * 1.35 - Math.abs(i - 3) * .06));
    o[4] = k;
    if (i === FAR) { o[0] = x; o[1] = y; o[2] = w * mix(.8, 1, k); o[3] = d * mix(.8, 1, k); return; }
    o[0] = x; o[1] = mix((1 - slab) * 228, y, k); o[2] = mix(420, w, k); o[3] = mix(420, d, k);
  });
  for (const id of order) { const [p, x, z] = AT[id], o = SHAPE[p]; pos[id] = [o[0] + x * o[4], o[1] + 14, z * o[4]]; }
}
/* a point on the curve between two parts, k from 0 to 1 */
function along(a, b, k) {
  const p = pos[a], q = pos[b], same = Math.abs(p[1] - q[1]) < 40, m = (p[1] + q[1]) / 2, j = 1 - k;
  const y1 = same ? p[1] + 62 : m, y2 = same ? q[1] + 62 : m;
  const w0 = j * j * j, w1 = 3 * j * j * k, w2 = 3 * j * k * k, w3 = k * k * k;
  return [(w0 + w1) * p[0] + (w2 + w3) * q[0], w0 * p[1] + w1 * y1 + w2 * y2 + w3 * q[1], (w0 + w1) * p[2] + (w2 + w3) * q[2]];
}

/* ── what's on the page ── */
/* the arrowheads sit outside the map: hiding the map would hide them everywhere */
document.body.insertAdjacentHTML('beforeend', `<svg width="0" height="0" style="position:absolute" aria-hidden="true">${HEADS}</svg>`);
const tag = id => esc(P[id].tag) + (quiet(P[id].status) ? '' : ' · ' + STATUS[P[id].status]);
const map = document.createElement('div');
map.className = 'map';
map.innerHTML = '<canvas aria-hidden="true"></canvas><span class="mark" aria-hidden="true">youdaheDB</span>' +
  PLANES.map(p => `<span class="plane-t">${p[0]}</span>`).join('') +
  order.map(id => `<button type="button" class="node c-${AT[id][3]}" data-id="${id}"><b>${esc(P[id].name)}</b><span>${tag(id)}</span></button>`).join('') +
  '<div class="foot-row"><p class="state"></p><button type="button" class="btn foldb"></button></div>';
const plain = document.createElement('div');
plain.className = 'plain';
plain.innerHTML = [...new Set(order.map(i => P[i].layer))].map(l => `<h3>${l}</h3>` + order.filter(i => P[i].layer === l).map(i => `<button type="button" data-id="${i}"><b>${esc(P[i].name)}</b><span>${tag(i)}</span></button>`).join('')).join('');
const open = document.createElement('section');
open.className = 'open';
stage.append(map, plain, open);
const canvas = map.firstChild, g = canvas.getContext('2d'), mark = map.querySelector('.mark'), stateBox = map.querySelector('.state'), foldBtn = map.querySelector('.foldb');
const nodeOf = {}; map.querySelectorAll('.node').forEach(b => { nodeOf[b.dataset.id] = b; });
const planeT = [...map.querySelectorAll('.plane-t')];
const narrow = matchMedia('(max-width:900px)'), small = () => narrow.matches;
function setFold(v) { foldTo = v; if (calm.matches) fold = v; foldBtn.textContent = v ? 'Fold it up' : 'Open it up'; map.classList.toggle('folded', !v); wake(); }
foldBtn.addEventListener('click', () => { endTour(); setFold(foldTo ? 0 : 1); });

/* ── colours: one meaning each, the same as in the drawings ── */
let mixed = new Map(), C, dark;
function colours() {
  mixed.clear();
  dark = !(document.documentElement.classList.contains('light') || document.body.classList.contains('light'));
  C = dark ? { w: '232,234,238', mem: '84,160,255', disk: '46,206,148', wip: '250,178,25', plan: '150,155,165', ink: '255,255,255', bg: '0,0,0' }
           : { w: '52,56,64', mem: '31,111,208', disk: '15,125,86', wip: '190,125,0', plan: '120,124,132', ink: '8,9,10', bg: '251,251,250' };
}
colours();
for (const el of [document.documentElement, document.body]) new MutationObserver(() => { colours(); wake(); }).observe(el, { attributes: true, attributeFilter: ['class'] });

/* ── the camera ── */
const HOME = { x: 120, y: 0, z: 0, zoom: 1 }, VIEW = { yaw: -.3, pitch: .4 }, LOGO = { yaw: Math.PI / 4, pitch: .293 };
const cam = { ...HOME, ...VIEW }, aim = { ...HOME, ...VIEW };
let W = 0, H = 0, K = 1, mid = 0, px = 0, py = 0, head = 84, sx = 0, sh = 0;
function size() {
  W = map.clientWidth; H = map.clientHeight;
  const d = Math.min(2, devicePixelRatio || 1);
  canvas.width = W * d; canvas.height = H * d; g.setTransform(d, 0, 0, d, 0, 0); g.lineJoin = 'round';
  head = small() ? 10 : 124; mid = head + (H - head - 34) / 2;
}
/* whatever way it's turned, the whole map fits below the heading */
function fit() {
  const c = { x: cam.x, y: cam.y, z: cam.z, zoom: cam.zoom }; Object.assign(cam, HOME); K = 1; sx = sh = 0;
  let l = 1e9, r = -1e9, t = 1e9, b = -1e9; const far = SHAPE[FAR][4];
  SHAPE.forEach(([x, y, w, d], i) => { for (const u of [-1, 1]) for (const v of [-1, 1]) {
    const q = project([(i === FAR ? mix(0, x, far) : x) + u * w / 2 * (i === FAR ? far : 1), y + (v < 0 ? 40 : 0) * far, v * d / 2 * (i === FAR ? far : 1)]); l = Math.min(l, q[0]); r = Math.max(r, q[0]); t = Math.min(t, q[1]); b = Math.max(b, q[1]); } });
  Object.assign(cam, c);
  /* folded up, it sits in the part of the map that's on the screen */
  const room = mix(Math.min(H, innerHeight - (small() ? 0 : 60)) - head - (small() ? 120 : 215), H - head - (small() ? 50 : 84), far), m2 = mix(head + room / 2 + 10, mid, far);
  K = Math.min(1.05, (W - (small() ? 24 : 70)) / (r - l), room / (b - t));
  const whole = clamp((1.45 - cam.zoom) / .45); /* a close-up centres on its node instead */
  sx = (W / 2 - (l + r) / 2) * K * whole; sh = ((mid - (t + b) / 2) * K + m2 - mid) * whole + (tour ? Math.min(H, innerHeight - 190) / 2 + 20 - mid : 0) * (1 - whole);
}
let sy = 0, cy = 1, sp = 0, cp = 1;
function project(p) {
  const x = p[0] - cam.x, y = p[1] - cam.y, z = p[2] - cam.z;
  const X = x * cy + z * sy, Z = z * cy - x * sy, Y = y * cp - Z * sp, D = Z * cp + y * sp;
  const s = 3400 / Math.max(400, 3400 - D * Math.min(cam.zoom, 2)), k = K * cam.zoom * s;
  return [W / 2 + X * k + sx, mid - Y * k + sh, k];
}

/* ── the engine in miniature ── */
const sim = { mem: 3, log: 3, l0: 1, l1: 2, next: 0, wait: .5, moving: [], hits: {} };
const HOP = .5;  /* seconds from one part to the next */
const send = (path, c, say, then) => sim.moving.push({ path, c, say, then, t: 0 });
function live(dt) {
  if ((sim.wait -= dt) <= 0) {
    const q = REQUESTS[sim.next++ % REQUESTS.length]; sim.wait = 1.25;
    if (q.kind === 'read') { const end = q.path[q.path.length - 1]; send(q.path, 'w', q.say, () => send([...q.path].reverse(), AT[end][3])); }
    else send(q.path, 'w', q.say, () => send(['commit', 'wal'], 'disk', '1. log', () => { sim.log = Math.min(7, sim.log + 1); send(['commit', 'memtable'], 'mem', '2. memory', stored); }));
  }
  for (const m of sim.moving) {
    const was = Math.floor(m.t); m.t += dt / HOP; const is = Math.floor(m.t), n = m.path.length - 1;
    if (is > was && is <= n) sim.hits[m.path[is]] = clock;
    if (m.t >= n && !m.done) { m.done = true; if (m.then) m.then(); }
  }
  sim.moving = sim.moving.filter(m => m.t < m.path.length - 1 + .5);
  tell();
}
function stored() {
  if (++sim.mem < 8) return;
  sim.mem = 0;  /* full: it becomes a file, and the log starts again */
  send(['memtable', 'levels'], 'disk', 'flush', () => { sim.l0++; sim.log = 0; send(['levels', 'manifest'], 'disk', 'add a file'); if (sim.l0 >= 4) setTimeout(() => { sim.l0 = 0; sim.l1 = sim.l1 >= 6 ? 2 : sim.l1 + 1; tell(); wake(); }, 1400); });
}
let told = '';
function tell() { const t = `Simulated: ${sim.mem} of 8 in memory, ${sim.l0} of 4 files in L0`; if (t !== told) stateBox.textContent = told = t; }
tell();

/* ── drawing a frame ── */
let hover = null, clock = 0, last = 0, raf = 0, seen = true, frames = 0, held = 0;
const line = (pts, style, w, dash) => { g.beginPath(); pts.forEach((p, i) => i ? g.lineTo(p[0], p[1]) : g.moveTo(p[0], p[1])); g.strokeStyle = style; g.lineWidth = w; g.setLineDash(dash || []); g.stroke(); };
const face = (pts, style) => { g.beginPath(); pts.forEach((p, i) => i ? g.lineTo(p[0], p[1]) : g.moveTo(p[0], p[1])); g.closePath(); g.fillStyle = style; g.fill(); };
const curve = (a, b, n = 20) => row(n + 1, i => project(along(a, b, i / n)));
/* the light a packet leaves behind it */
function packet(m, big) {
  const n = m.path.length - 1, tail = big ? .7 : .5, N = 12; let q = null; const c = C[m.c];
  if (m.t <= 0) return;
  for (let i = N; i >= 0; i--) {
    const t = Math.min(n, m.t - tail * i / N); if (t < 0) continue;
    const s = Math.min(n - 1, Math.floor(t)), p = project(along(m.path[s], m.path[s + 1], t - s));
    if (q) { const a = 1 - i / N; line([q, p], `rgba(${c},${a * .22})`, (big ? 12 : 7) * a); line([q, p], `rgba(${c},${a})`, (big ? 3.2 : 2) * mix(.4, 1, a)); }
    q = p;
  }
  if (!q || m.t > n) return;
  g.fillStyle = `rgb(${dark ? C.ink : c})`; g.beginPath(); g.arc(q[0], q[1], big ? 4.5 : 2.6, 0, 7); g.fill();
  if (m.say && !small() && cam.zoom < 1.6) {
    g.font = '11.5px "Geist Mono",ui-monospace,Menlo,monospace'; const w = g.measureText(m.say).width, a = clamp(Math.min(m.t * 3, (n - m.t) * 5));
    g.globalAlpha = a; g.fillStyle = `rgba(${C.bg},.86)`; g.fillRect(q[0] + 9, q[1] - 21, w + 10, 18); g.fillStyle = `rgb(${m.c === 'w' ? C.ink : c})`; g.fillText(m.say, q[0] + 14, q[1] - 8); g.globalAlpha = 1;
  }
}
/* a colour already mixed with the background, so one fill covers what's behind */
const tint = (c, k, a) => {
  const key = c + Math.round(k * 50) + '/' + Math.round(a * 50); let v = mixed.get(key);
  if (!v) { const [x, y] = [C[c], C.bg].map(q => q.split(',')); mixed.set(key, v = `rgba(${x.map((q, i) => Math.round(+y[i] + (q - y[i]) * k)).join()},${a})`); }
  return v;
};
/* a block standing on a layer, lit from above */
function block(o, x, y, z, w, d, h, c, a, bright, dashed) {
  const X = o[0] + x, Z = z, P8 = (u, v, t) => project([X + u * w / 2, y + t, Z + v * d / 2]);
  const s = sy < 0 ? 1 : -1, t = [P8(-1, -1, h), P8(1, -1, h), P8(1, 1, h), P8(-1, 1, h)], f = [t[3], t[2], P8(1, 1, 0), P8(-1, 1, 0)], e = [s > 0 ? t[2] : t[3], s > 0 ? t[1] : t[0], P8(s, -1, 0), P8(s, 1, 0)];
  if (dashed) { const st = `rgba(${C[c]},${a * .8})`; line([...t, t[0]], st, 1, [3, 3]); line([f[0], f[3], f[2], f[1]], st, 1, [3, 3]); line([e[2], e[1]], st, 1, [3, 3]); line([e[2], e[3]], st, 1, [3, 3]); return; }
  const lift = h < 3 ? .16 : 1, top = (dark ? .78 : .5) * lift + bright * .22, fr = (dark ? .34 : .3) * lift + bright * .2, si = (dark ? .17 : .72) * lift + bright * .12;
  for (const [q, k] of [[e, si], [f, fr], [t, top]]) face(q, tint(c, Math.min(1, k), a));
  g.setLineDash([]); g.strokeStyle = `rgba(${C[c]},${(h < 3 ? .4 : .9) * a})`; g.lineWidth = .7; g.beginPath(); t.forEach((p, i) => i ? g.lineTo(p[0], p[1]) : g.moveTo(p[0], p[1])); g.closePath(); g.stroke();
}
function draw() {
  unfold();
  const f = ease(clamp(fold * 1.15)); const yaw = mix(LOGO.yaw, cam.yaw, f), pitch = mix(LOGO.pitch, cam.pitch, f);
  sy = Math.sin(yaw); cy = Math.cos(yaw); sp = Math.sin(pitch); cp = Math.cos(pitch);
  fit(); g.clearRect(0, 0, W, H);

  /* the slabs, from the ground up */
  [6, 5, FAR, 4, 3, 2, 1, 0].forEach(i => {
    const [x, y, w, d, k] = SHAPE[i], far = i === FAR, slab = PLANES[i][5], lead = LEAD.includes(i);
    if (far && k < .02) return;
    const at = (u, v, dy = 0) => project([x + u * w / 2, y - dy, v * d / 2]), s = sy < 0 ? 1 : -1, T = 9;
    const box = [at(-1, -1), at(1, -1), at(1, 1), at(-1, 1)], front = [box[3], box[2], at(1, 1, T), at(-1, 1, T)], side = [s > 0 ? box[2] : box[3], s > 0 ? box[1] : box[0], at(s, -1, T), at(s, 1, T)];
    const solid = far ? 0 : lead ? (1 - k) * [1, .62, .32][slab] : 0, glass = far ? .035 * k : (dark ? .062 : .04) * k, show = far ? k : lead ? 1 : k;
    face(box, `rgba(${C.bg},${.5 * k})`); face(box, `rgba(${C.ink},${solid + glass})`);
    if (far) line([...box, box[0]], `rgba(${C.ink},${.34 * k})`, 1, [7, 6]);
    else {
      face(front, `rgba(${C.ink},${(dark ? .2 : .12) * k})`); face(side, `rgba(${C.ink},${(dark ? .1 : .2) * k})`);
      const rim = [...box, box[0]]; line(rim, `rgba(${C.ink},${(dark ? .05 : .025) * show * k})`, 16); line(rim, `rgba(${C.ink},${(dark ? .12 : .05) * show * k})`, 6); line(rim, `rgba(${C.ink},${(dark ? .72 : .5) * show * k})`, 1.1);
    }
    const t = at(-1, 1, T); planeT[i].style.transform = `translate(${t[0]}px,${t[1]}px)`;
  });
  if (fold < .5) { const b = project([0, -228, 0]), low = project([SHAPE[5][0] - SHAPE[5][2] / 2, -228, SHAPE[5][3] / 2]); mark.style.transform = `translate(${b[0]}px,${Math.max(b[1], low[1]) + (small() ? 12 : 20)}px) translateX(-50%)`; }

  const pick = hover, pals = pick ? near(pick) : null, path = tour ? tour.steps.slice(0, at + 1).map(s => s[0]).filter(Boolean) : null, main = pick || (path && path[path.length - 1]);
  const on = id => pick ? id === pick || pals.includes(id) : path ? path.includes(id) : true, open2 = clamp((fold - .72) / .28);
  if (open2 > 0) {
    /* the quiet lines are one stroke; only lit and planned ones are drawn apart */
    g.beginPath();
    for (const [a, b, kind] of EDGES) {
      if (kind === 'plan' || (pick && (a === pick || b === pick))) continue;
      curve(a, b, 16).forEach((p, i) => i ? g.lineTo(p[0], p[1]) : g.moveTo(p[0], p[1]));
    }
    g.setLineDash([]); g.lineWidth = 1; g.strokeStyle = `rgba(${C.w},${open2 * (pick || path ? .05 : dark ? .17 : .24)})`; g.stroke();
    for (const [a, b, kind] of EDGES) {
      if (kind !== 'plan' && !(pick && (a === pick || b === pick))) continue;
      const hot = pick && (a === pick || b === pick), c = kind === 'plan' ? 'plan' : hot ? AT[a === pick ? b : a][3] : 'w';
      line(curve(a, b), `rgba(${C[c]},${open2 * (hot ? .95 : pick || path ? .05 : kind === 'plan' ? .3 : dark ? .17 : .24)})`, hot ? 1.8 : 1, kind === 'plan' ? [5, 6] : null);
    }
    if (path) for (let i = 1; i < path.length; i++) if (path[i] !== path[i - 1]) { const q = curve(path[i - 1], path[i]), c = C[AT[path[i]][3]]; line(q, `rgba(${c},.16)`, 9); line(q, `rgba(${c},.85)`, 2); }
  }
  const drawn = order.map(id => [id, project(pos[id])]);
  /* back to front on each layer, lowest layer first */
  const back = id => { const [p, x, z] = AT[id]; return (p === FAR ? -3.6 : -p) * 1e4 + (z * cy - x * sy); };
  for (const id of [...order].sort((a, b) => back(a) - back(b))) {
    const [pl, x, z, c] = AT[id], o = SHAPE[pl], k = clamp((o[4] - .7) / .3), full = on(id); if (k <= 0) continue;
    const hit = Math.max(0, 1 - (clock - (sim.hits[id] ?? -9)) / .7), bright = id === main ? .9 : !pick && !path ? hit * .8 : 0, a = k * (full ? 1 : .2), grow = 1.06 * (small() ? 1.35 : 1);
    MODEL[id]().map(b => [b, (b[1] * cy - b[0] * sy) + b[2] * .01]).sort((p, q) => p[0][2] - q[0][2] > 2 || q[0][2] - p[0][2] > 2 ? p[0][2] - q[0][2] : p[1] - q[1])
      .forEach(([[dx, dz, y0, w, d, h]]) => block(o, x * o[4] + dx * grow, o[1] + y0 * grow * k, z * o[4] + dz * grow, w * grow, d * grow, h * grow * k, c, a, bright, c === 'plan'));
    const p = project([o[0] + x * o[4], o[1] + 12, z * o[4]]), foot = project([o[0] + x * o[4], o[1], z * o[4] + 38]), b = nodeOf[id];
    b.style.transform = `translate(${p[0].toFixed(1)}px,${p[1].toFixed(1)}px)`;
    /* these two move the label's box, so only when it shows */
    const drop = Math.round(foot[1] - p[1]); if (drop !== b.drop) { b.drop = drop; b.style.setProperty('--r', drop + 'px'); b.style.setProperty('--w', Math.round(46 * p[2]) + 'px'); }
    b.classList.toggle('dim', !full); b.y = foot[1];
  }
  if (open2 >= 1) {
    if (pick) EDGES.forEach(([a, b, kind], i) => { if (kind !== 'plan' && (a === pick || b === pick)) packet({ path: [a, b], t: (clock * .9 + i * .37) % 1.5, c: AT[b][3] }); });
    else if (path) { if (tourFrom && tourFrom !== main) packet({ path: [tourFrom, main], t: Math.min(1, (clock - tourT) / .8), c: AT[main][3] }, true); }
    else sim.moving.forEach(m => packet(m));
  }
  if (frames++ % 8 === 0) declutter(drawn, main);
}
/* when two names would cross, the one further away steps back */
function declutter(drawn, first) {
  const kept = [];
  [...drawn].sort((a, b) => (b[0] === first) - (a[0] === first) || b[1][2] - a[1][2]).forEach(([id, p]) => {
    const b = nodeOf[id], w = (b.w = b.w || b.firstChild.offsetWidth) / 2 + 3, y = b.y || p[1], box = [p[0] - w, y, p[0] + w, y + 19];
    const hit = kept.some(k => box[0] < k[2] && box[2] > k[0] && box[1] < k[3] && box[3] > k[1]);
    b.classList.toggle('mute', hit); if (!hit) kept.push(box);
  });
}
function frame(t) {
  raf = 0;
  const dt = Math.min(.05, (t - last) / 1000 || 0); last = t;
  if (!calm.matches) {
    clock += dt; if (welcome && !document.querySelector('.intro')) held += dt;  /* the site's own intro goes first */
    fold = foldTo > fold ? Math.min(foldTo, fold + dt / 1.9) : Math.max(foldTo, fold - dt / 1.3);
    if (fold === 1 && !hover && !tour) live(dt);
  }
  const e = calm.matches ? 1 : 1 - Math.exp(-dt * (diving ? 7 : 3.4));
  const sway = calm.matches || drag ? 0 : Math.sin(clock * .2) * .05;
  for (const k of ['x', 'y', 'z', 'zoom']) cam[k] += (aim[k] - cam[k]) * e;
  cam.yaw += (aim.yaw + sway + px * .04 - cam.yaw) * (drag ? .35 : e); cam.pitch += (aim.pitch + py * .02 - cam.pitch) * (drag ? .35 : e);
  if (welcome && held > .95) { welcome = false; setFold(1); }
  draw();
  if (running()) raf = requestAnimationFrame(frame);
}
/* it opens as the logo, once, then comes apart */
let welcome = !calmNow;
const running = () => seen && !document.hidden && !stage.classList.contains('is-open') && (!calm.matches || drag);
/* with reduced motion the map only redraws when something changes */
function wake() { if (!raf && W && !stage.classList.contains('is-open')) { raf = requestAnimationFrame(frame); } }
setFold(foldTo);
new ResizeObserver(() => { if (map.clientWidth) { size(); order.forEach(id => { nodeOf[id].w = 0; }); wake(); } }).observe(map);
new IntersectionObserver(e => { seen = e[e.length - 1].isIntersecting; wake(); }).observe(stage);
document.addEventListener('visibilitychange', wake);
if (document.fonts) document.fonts.ready.then(() => { order.forEach(id => { nodeOf[id].w = 0; }); wake(); });

/* ── turning it, and pointing at things ── */
let drag = null, dragged = false;
map.addEventListener('pointerdown', e => { if (e.button) return; drag = { x: e.clientX, y: e.clientY, yaw: aim.yaw, pitch: aim.pitch }; dragged = false; });
addEventListener('pointermove', e => {
  if (drag) {
    const dx = e.clientX - drag.x, dy = e.clientY - drag.y;
    if (!dragged && Math.hypot(dx, dy) < 6) return;
    if (!dragged) { dragged = true; map.classList.add('turning'); }
    aim.yaw = Math.max(-.85, Math.min(.85, drag.yaw + dx * .0022)); aim.pitch = Math.max(.16, Math.min(.8, drag.pitch + dy * .002)); wake();
  } else if (e.pointerType === 'mouse' && W) { px = e.clientX / innerWidth * 2 - 1; py = e.clientY / innerHeight * 2 - 1; }
}, { passive: true });
const drop = () => { drag = null; map.classList.remove('turning'); };
addEventListener('pointerup', drop); addEventListener('pointercancel', drop);
map.addEventListener('click', e => { if (dragged) { dragged = false; e.stopPropagation(); e.preventDefault(); } }, true);
const point = id => { hover = id; order.forEach(i => nodeOf[i].classList.toggle('hot', i === id)); wake(); };
map.addEventListener('pointerover', e => { const b = e.target.closest('.node'); if (e.pointerType === 'mouse' && !drag) point(b ? b.dataset.id : null); });
map.addEventListener('pointerleave', () => point(null));
map.addEventListener('focusin', e => { if (e.target.matches('.node:focus-visible')) point(e.target.dataset.id); });
map.addEventListener('focusout', () => point(null));

/* ── opening a part ── */
let now = null, diving = 0;
/* the part's neighbours: what reaches it on the left, what it reaches on the right */
const slab = (x, y, r, cls = '') => `<path d="M${x} ${y - r * .55}l${r} ${r * .55}-${r} ${r * .55}-${r}-${r * .55}z" class="sl ${cls}"/>`;
function around(id) {
  const ins = EDGES.filter(e => e[1] === id), outs = EDGES.filter(e => e[0] === id), rows = Math.max(ins.length, outs.length, 2), h = rows * 34 + 16, my = h / 2;
  const side = (list, left) => list.map((e, i) => {
    const o = left ? e[0] : e[1], y = my + (i - (list.length - 1) / 2) * 34, x = left ? 150 : 370, ex = left ? 224 : 296, plan = e[2] === 'plan', c = AT[o][3];
    const d = left ? `M${x + 12} ${y}C${x + 45} ${y} ${ex - 35} ${my} ${ex} ${my}` : `M${ex} ${my}C${ex + 35} ${my} ${x - 45} ${y} ${x - 12} ${y}`;
    return `<path d="${d}" class="e ${plan ? 'plan' : ''}"/>` + (plan || calm.matches ? '' : `<circle r="2.6" class="p"><animateMotion dur="1.9s" begin="-${(i * .47 + (left ? 0 : .9)).toFixed(2)}s" repeatCount="indefinite" path="${d}"/></circle>`) +
      `<g class="nb c-${c}" data-id="${o}" role="button" tabindex="0"><rect x="${left ? 0 : 356}" y="${y - 16}" width="164" height="32" class="hit"/>${slab(x, y, 10)}<text x="${left ? x - 17 : x + 17}" y="${y + 4.5}" text-anchor="${left ? 'end' : 'start'}">${esc(P[o].name.split(',')[0])}</text></g>`;
  }).join('');
  return `<svg class="around" viewBox="-16 0 552 ${h}" role="group" aria-label="What ${esc(P[id].name)} is connected to">${side(ins, true)}${side(outs, false)}<g class="me c-${AT[id][3]}">${slab(260, my + 12, 28, 'lo')}${slab(260, my, 28, 'mi')}${slab(260, my - 12, 28, 'hi')}</g></svg>`;
}
function detail(id) {
  const p = P[id], i = order.indexOf(id), prev = order[(i + order.length - 1) % order.length], next = order[(i + 1) % order.length];
  return `<div class="crumb"><button class="btn" type="button" data-back>← Whole map</button><span>${esc(p.layer)}</span><span class="sp"></span><span class="pstat ${p.status}">${STATUS[p.status]}</span></div>` +
    `<div class="top"><div><h2 tabindex="-1">${esc(p.name)}</h2><p class="one">${esc(p.line)}</p></div>${around(id)}</div>` +
    `<figure><div class="scroll"><svg class="draw" viewBox="0 0 960 ${p.h}" role="img" aria-label="${esc(p.cap)}">${p.draw()}</svg></div><figcaption>${esc(p.cap)}</figcaption></figure>${p.code ? `<div class="src"><h3>${esc(p.codeName)}</h3><pre>${esc(p.code)}</pre></div>` : ''}` +
    `<div class="cols"><div><h3>${jobs[id] ? 'What happens' : 'How it works'}</h3><ol>${p.steps.map(s => `<li>${esc(s)}</li>`).join('')}</ol></div><div><h3>Why it’s like this</h3><p>${esc(p.why)}</p></div>` +
    `<div><h3>Numbers</h3><dl>${p.nums.map(([k, v]) => `<dt>${esc(k)}</dt><dd>${esc(v)}</dd>`).join('')}</dl><h3>Read the code</h3><div class="links">${p.links.map(([t, u]) => `<a href="${u}" target="_blank" rel="noopener">${esc(t)}</a>`).join('')}</div></div></div>` +
    `<div class="on"><button class="btn" type="button" data-id="${prev}">← ${esc(P[prev].name)}</button><button class="btn" type="button" data-id="${next}">${esc(P[next].name)} →</button></div>`;
}
/* light runs along the arrows of an opened drawing, in the arrow's direction */
function enliven() {
  if (calm.matches) return;
  const svg = open.querySelector('figure svg');
  svg.querySelectorAll('polyline[marker-end]:not(.plan)').forEach((l, i) => {
    const q = [...l.points]; let len = 0; for (let k = 1; k < q.length; k++) len += Math.hypot(q[k].x - q[k - 1].x, q[k].y - q[k - 1].y);
    const dur = Math.max(1.1, len / 130).toFixed(2);
    l.insertAdjacentHTML('afterend', `<circle r="3.4" class="p ${l.classList.contains('bad') ? 'bad' : ''}"><animateMotion dur="${dur}s" begin="-${(i * .41).toFixed(2)}s" repeatCount="indefinite" path="M${q.map(p => p.x + ' ' + p.y).join('L')}"/></circle>`);
  });
  [...svg.children].forEach((el, i) => { if (!el.classList.contains('p')) el.animate([{ opacity: 0 }, { opacity: 1 }], { duration: 320, delay: Math.min(700, i * 13), fill: 'backwards', easing: 'ease-out' }); });
}
function toStage() { scrollTo({ top: stage.getBoundingClientRect().top + scrollY - 72, behavior: 'instant' }); }
const goHome = () => Object.assign(aim, HOME);
const HOUSE = id => { const [p, x, z] = AT[id]; return [PLANES[p][1] + x, PLANES[p][2] + 14, z]; };  /* where it stands when the map is open */
/* a tour keeps some of the map around the part it's on; opening one goes right up to it */
const lookAt = (id, zoom) => { const p = HOUSE(id), t = zoom < 2; Object.assign(aim, { x: t ? clamp(p[0], -260, 620) : p[0], y: t ? clamp(p[1], -290, 290) : p[1], z: p[2], zoom }); };
let away = 0;
function show(id, opts) {
  if (id && !P[id]) id = null;
  if (id === now) return;
  const was = now, quick = calm.matches || (opts && opts.first); now = id;
  clearTimeout(diving); diving = 0; point(null);
  if (id) {
    if (!was) away = scrollY;
    welcome = false; if (!fold || !foldTo) setFold(1);
    const land = () => {
      diving = 0; open.innerHTML = detail(id); enliven();
      stage.classList.add('is-open'); toStage();
      open.querySelector('h2').focus({ preventScroll: true });
      if (was && !calm.matches) open.animate([{ opacity: 0, transform: 'translateY(10px)' }, { opacity: 1, transform: 'none' }], { duration: 260, easing: 'ease-out' });
    };
    document.title = P[id].name + ' — youdaheDB docs';
    if (stage.classList.contains('is-open') || quick) land();
    else { lookAt(id, 6); map.classList.add('diving'); wake(); diving = setTimeout(land, 520); }
  } else {
    stage.classList.remove('is-open'); map.classList.remove('diving');
    if (was) { const p = pos[was]; Object.assign(cam, { x: p[0], y: p[1], z: p[2], zoom: quick ? 1 : 4 }); }
    fold = 1; goHome(); wake();
    document.title = 'Docs — youdaheDB';
    scrollTo({ top: away, behavior: 'instant' });
    const b = small() ? plain.querySelector(`[data-id="${was}"]`) : nodeOf[was];
    if (b) b.focus({ preventScroll: true });
    point(null);
  }
  if (!opts || !opts.quiet) history.pushState(null, '', id ? '#map-' + id : location.pathname + location.search);
}
stage.addEventListener('click', e => {
  if (e.target.closest('[data-back]')) return show(null);
  const b = e.target.closest('[data-id]');
  if (b) { endTour(); show(b.dataset.id); }
});
stage.addEventListener('keydown', e => {
  const b = e.target.closest('g[data-id]');
  if (b && (e.key === 'Enter' || e.key === ' ')) { e.preventDefault(); show(b.dataset.id); }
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
let tour = null, at = 0, tourFrom = null, tourT = 0;
function paint(from) {
  const [id, words] = tour.steps[at];
  stage.querySelectorAll('[data-id]').forEach(b => b.classList.toggle('now', b.dataset.id === id));
  tourFrom = from || null; tourT = clock; setFold(id ? 1 : 0); if (id) lookAt(id, 1.45); else goHome(); wake();
  const name = id ? P[id].name : 'youdaheDB';
  tourBox.innerHTML = `<div aria-live="polite"><span class="w">${esc(tour.name)} · ${at + 1} of ${tour.steps.length} · ${esc(name)}</span><p>${esc(words)}</p></div>` +
    `<div class="c"><button class="btn" data-t="look" ${id ? '' : 'disabled'}>Look inside</button><button class="btn" data-t="prev" ${at ? '' : 'disabled'}>Back</button><button class="btn primary" data-t="next">${at + 1 < tour.steps.length ? 'Next' : 'Done'}</button><button class="btn" data-t="end" aria-label="End the tour">✕</button></div>`;
}
function startTour(id) {
  welcome = false;
  if (now) show(null);
  tour = tours.find(t => t.id === id); at = 0; point(null);
  Object.assign(aim, VIEW); stage.parentNode.classList.add('touring'); map.classList.add('touring'); tourBox.hidden = false;
  scrollTo({ top: stage.getBoundingClientRect().top + scrollY - 60, behavior: calm.matches ? 'instant' : 'smooth' }); paint();
}
function step(d) {
  if (at + d < 0) return;
  if (at + d >= tour.steps.length) return endTour();
  const from = tour.steps[at][0]; at += d; paint(from);
}
function endTour() {
  if (!tour) return;
  tour = null; stage.parentNode.classList.remove('touring'); map.classList.remove('touring'); tourBox.hidden = true; goHome(); setFold(1);
  stage.querySelectorAll('.now').forEach(b => b.classList.remove('now'));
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
list.innerHTML = tours.map((t, i) => `<button class="btn ${i ? '' : 'primary'}" type="button" data-tour="${t.id}">${esc(t.name)}</button>`).join('');
list.addEventListener('click', e => { const b = e.target.closest('[data-tour]'); if (b) startTour(b.dataset.tour); });

const first = fromHash();
if (first) show(first, { quiet: true, first: true });
})();
