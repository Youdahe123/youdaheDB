/* The docs map: youdaheDB as a network you can turn in your hand. Each layer
   is a plane, each part a node on it, and light runs along the connections the
   code really has. Click a node to fly into it; a tour follows one write, read
   or crash. The parts themselves, words and drawings, are in docs-parts.js. */
(function(){
'use strict';
const { P, tours, esc } = window.YdbParts;
const stage = document.getElementById('stage'), tourBox = document.getElementById('tour');
if (!stage) return;
const STATUS = { run: 'Runs today', built: 'Built, not connected yet', wip: 'Being built', plan: 'Planned' };
const calm = matchMedia('(prefers-reduced-motion: reduce)');
const HEADS = `<defs>${['ma', 'mb'].map(i => `<marker id="${i}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="8" markerHeight="8" orient="auto-start-reverse"><path d="M0 0 10 5 0 10z" class="head ${i === 'mb' ? 'bad' : ''}"/></marker>`).join('')}</defs>`;

/* ── the world: x right, y up, z towards you ── */
const GAP = 152, level = i => (2.5 - i) * GAP;
/* name, centre x, height, width, depth */
const PLANES = [['Clients', -210, level(0), 1040, 250], ['Server', -210, level(1), 1040, 250], ['Data models', -210, level(2), 1040, 250],
  ['Engine', -210, level(3), 1040, 250], ['Storage', -210, level(4), 1040, 250], ['Foundation', -210, level(5), 1040, 190], ['Across machines', 600, level(2.6), 400, 380]];
/* part: plane, x and z from its centre, size, colour */
const AT = {
  app: [0, -300, 20, 15, 'w'],
  clients: [0, 0, -20, 17, 'w'],
  mcp: [0, 300, 20, 15, 'w'],
  wire: [1, -270, -15, 15, 'w'],
  server: [1, 10, 25, 20, 'w'],
  login: [1, 300, -15, 13, 'w'],
  docs: [2, -400, 25, 16, 'w'],
  indexes: [2, -200, -40, 14, 'w'],
  sql: [2, 0, 25, 14, 'w'],
  graph: [2, 200, -40, 16, 'w'],
  traverse: [2, 400, 25, 14, 'w'],
  commit: [3, -230, 0, 20, 'w'],
  threads: [3, 230, 0, 16, 'w'],
  wal: [4, -440, 30, 19, 'disk'],
  memtable: [4, -230, -30, 19, 'mem'],
  levels: [4, 0, 35, 19, 'disk'],
  sstable: [4, 150, -50, 14, 'disk'],
  bloom: [4, 290, 35, 14, 'mem'],
  manifest: [4, 440, -30, 14, 'disk'],
  recovery: [5, -330, 0, 14, 'w'],
  env: [5, 110, 0, 17, 'w'],
  pgwire: [6, -100, -95, 13, 'plan'],
  txn: [6, 100, -95, 13, 'plan'],
  ring: [6, -100, 85, 14, 'plan'],
  raft: [6, 100, 85, 19, 'wip']
};
/* who calls whom. "plan" edges aren't connected in the code yet. */
const EDGES = [['app', 'wire'], ['clients', 'wire'], ['mcp', 'wire'], ['wire', 'server'], ['login', 'server'],
  ['server', 'docs'], ['server', 'indexes'], ['server', 'sql'], ['server', 'graph'], ['server', 'traverse'],
  ['docs', 'indexes'], ['sql', 'docs'], ['traverse', 'graph'],
  ['docs', 'commit'], ['indexes', 'commit'], ['graph', 'commit'], ['docs', 'threads'], ['indexes', 'threads'], ['graph', 'threads'],
  ['commit', 'wal'], ['commit', 'memtable'], ['threads', 'memtable'], ['threads', 'levels'],
  ['memtable', 'levels'], ['levels', 'bloom'], ['levels', 'sstable'], ['levels', 'manifest'],
  ['wal', 'recovery'], ['manifest', 'recovery'], ['wal', 'env'], ['sstable', 'env'], ['manifest', 'env'],
  ['pgwire', 'sql', 'plan'], ['txn', 'commit', 'plan'], ['ring', 'raft', 'plan'], ['raft', 'commit', 'plan']];
/* the light on the map: what really travels, and in which direction */
const ROUTES = [
  [['clients', 'wire', 'server', 'docs', 'commit', 'wal'], 'w'], [['commit', 'memtable'], 'mem'], [['memtable', 'levels', 'sstable'], 'disk'],
  [['app', 'wire', 'server', 'sql', 'docs', 'threads', 'levels'], 'w'], [['levels', 'threads', 'graph', 'traverse', 'server'], 'disk'],
  [['mcp', 'wire', 'server', 'traverse', 'graph', 'threads', 'memtable'], 'mem'], [['levels', 'manifest', 'env'], 'disk'],
  [['login', 'server', 'indexes', 'commit', 'wal', 'env'], 'w'], [['server', 'wire', 'clients'], 'mem'], [['bloom', 'levels', 'threads', 'indexes', 'server'], 'mem']];

const order = Object.keys(AT);
const pos = {};
for (const id of order) { const [p, x, z] = AT[id], pl = PLANES[p]; pos[id] = [pl[1] + x, pl[2] + 30, z]; }
const near = id => EDGES.filter(e => e[0] === id || e[1] === id).map(e => e[0] === id ? e[1] : e[0]);
/* a point on the curve between two parts, k from 0 to 1 */
function along(a, b, k) {
  const p = pos[a], q = pos[b], same = Math.abs(p[1] - q[1]) < 40, m = (p[1] + q[1]) / 2, j = 1 - k;
  const y1 = same ? p[1] + 46 : m, y2 = same ? q[1] + 46 : m;
  const w0 = j * j * j, w1 = 3 * j * j * k, w2 = 3 * j * k * k, w3 = k * k * k;
  return [(w0 + w1) * p[0] + (w2 + w3) * q[0], w0 * p[1] + w1 * y1 + w2 * y2 + w3 * q[1], (w0 + w1) * p[2] + (w2 + w3) * q[2]];
}

/* ── what's on the page ── */
/* the arrowheads sit outside the map: hiding the map would hide them everywhere */
document.body.insertAdjacentHTML('beforeend', `<svg width="0" height="0" style="position:absolute" aria-hidden="true">${HEADS}</svg>`);
const map = document.createElement('div');
map.className = 'map';
map.innerHTML = '<canvas aria-hidden="true"></canvas>' +
  PLANES.map(p => `<span class="plane-t">${p[0]}</span>`).join('') +
  order.map(id => `<button type="button" class="node c-${AT[id][4]}" data-id="${id}"><b>${esc(P[id].name)}</b><span>${esc(P[id].tag)}${P[id].status === 'run' ? '' : ' · ' + STATUS[P[id].status]}</span></button>`).join('') +
  '<p class="hint">Drag to turn it</p>';
const plain = document.createElement('div');
plain.className = 'plain';
plain.innerHTML = [...new Set(order.map(i => P[i].layer))].map(l => `<h3>${l}</h3>` + order.filter(i => P[i].layer === l).map(i => `<button type="button" data-id="${i}"><b>${esc(P[i].name)}</b><span>${esc(P[i].tag)}${P[i].status === 'run' ? '' : ' · ' + STATUS[P[i].status]}</span></button>`).join('')).join('');
const open = document.createElement('section');
open.className = 'open';
stage.append(map, plain, open);
const canvas = map.firstChild, g = canvas.getContext('2d');
const nodeOf = {}; map.querySelectorAll('.node').forEach(b => { nodeOf[b.dataset.id] = b; });
const planeT = [...map.querySelectorAll('.plane-t')];
const narrow = matchMedia('(max-width:900px)'), small = () => narrow.matches;

/* ── colours: one meaning each, the same as in the drawings ── */
let C, dark, glow = {};
function colours() {
  dark = !(document.documentElement.classList.contains('light') || document.body.classList.contains('light'));
  C = dark ? { w: '225,235,255', mem: '76,157,255', disk: '38,214,150', wip: '250,178,25', plan: '165,175,195', ink: '255,255,255', bg: '0,0,0' }
           : { w: '30,36,50', mem: '31,111,208', disk: '15,125,86', wip: '190,125,0', plan: '110,118,130', ink: '8,9,10', bg: '251,251,250' };
  glow = {};
  for (const c of ['w', 'mem', 'disk', 'wip', 'plan']) {
    const s = document.createElement('canvas'); s.width = s.height = 128;
    const x = s.getContext('2d'), r = x.createRadialGradient(64, 64, 0, 64, 64, 64), a = dark ? 1 : .5;
    r.addColorStop(0, `rgba(${C[c]},${.75 * a})`); r.addColorStop(.25, `rgba(${C[c]},${.26 * a})`); r.addColorStop(.6, `rgba(${C[c]},${.06 * a})`); r.addColorStop(1, `rgba(${C[c]},0)`);
    x.fillStyle = r; x.fillRect(0, 0, 128, 128); glow[c] = s;
  }
}
colours();
new MutationObserver(() => { colours(); wake(); }).observe(document.documentElement, { attributes: true, attributeFilter: ['class'] });
new MutationObserver(() => { colours(); wake(); }).observe(document.body, { attributes: true, attributeFilter: ['class'] });

/* ── the camera ── */
const HOME = { x: 22, y: 0, z: 0, zoom: 1 };
const VIEW = { yaw: -.26, pitch: .4 };
const cam = { ...HOME, yaw: -.62, pitch: .62 }, aim = { ...HOME, ...VIEW };
let W = 0, H = 0, K = 1, mid = 0, px = 0, py = 0, head = 84, sx = 0, sh = 0;
function size() {
  W = map.clientWidth; H = map.clientHeight;
  const d = Math.min(2, devicePixelRatio || 1);
  canvas.width = W * d; canvas.height = H * d; g.setTransform(d, 0, 0, d, 0, 0);
  head = small() ? 10 : 124; mid = head + (H - head) / 2;
}
/* whatever way it's turned, the whole map fits below the heading */
function fit() {
  const c = { x: cam.x, y: cam.y, z: cam.z, zoom: cam.zoom }; Object.assign(cam, HOME); K = 1; sx = sh = 0;
  let l = 1e9, r = -1e9, t = 1e9, b = -1e9;
  for (const [, x, y, w, d] of PLANES) for (const u of [-1, 1]) for (const v of [-1, 1]) { const q = project([x + u * w / 2, y, v * d / 2]); l = Math.min(l, q[0]); r = Math.max(r, q[0]); t = Math.min(t, q[1]); b = Math.max(b, q[1]); }
  Object.assign(cam, c);
  K = Math.min((W - 60) / (r - l), (H - head - 60) / (b - t));
  const near = Math.max(0, Math.min(1, (1.45 - cam.zoom) / .45)); /* a close-up centres on its node instead */
  sx = (W / 2 - (l + r) / 2) * K * near; sh = (mid - (t + b) / 2) * K * near;
}
let sy = 0, cy = 1, sp = 0, cp = 1;
function project(p) {
  const x = p[0] - cam.x, y = p[1] - cam.y, z = p[2] - cam.z;
  const X = x * cy + z * sy, Z = z * cy - x * sy, Y = y * cp - Z * sp, D = Z * cp + y * sp;
  const s = 2600 / Math.max(300, 2600 - D * Math.min(cam.zoom, 2)), k = K * cam.zoom * s;
  return [W / 2 + X * k + sx, mid - Y * k + sh, k];
}
/* bits of dust, so turning the map has depth */
const dust = Array.from({ length: 150 }, (_, i) => { const r = n => { const v = Math.sin(i * 91.7 + n * 47.3) * 43758.5; return v - Math.floor(v); }; return [(r(1) - .5) * 2600, (r(2) - .5) * 1500, (r(3) - .5) * 1700, .4 + r(4) * 1.1]; });

/* ── drawing a frame ── */
let hover = null, lit = null, clock = 0, last = 0, raf = 0, seen = true, frames = 0;
const line = (pts, style, w, dash) => { g.beginPath(); pts.forEach((p, i) => i ? g.lineTo(p[0], p[1]) : g.moveTo(p[0], p[1])); g.strokeStyle = style; g.lineWidth = w; g.setLineDash(dash || []); g.stroke(); };
const curve = (a, b, from = 0, to = 1, n = 22) => Array.from({ length: n + 1 }, (_, i) => project(along(a, b, from + (to - from) * i / n)));
function orb(c, x, y, r, a) { g.globalAlpha = a; g.drawImage(glow[c], x - r, y - r, r * 2, r * 2); g.globalAlpha = 1; }
/* a packet of light with its tail; k runs along the whole route */
function packet(route, k, c, big) {
  const n = route.length - 1, tail = big ? .5 : .34, N = 12; let q = null;
  if (k <= 0 || k >= n + tail) return;
  for (let i = N; i >= 0; i--) {
    const t = Math.min(n, k - tail * i / N); if (t < 0) continue;
    const s = Math.min(n - 1, Math.floor(t)), p = project(along(route[s], route[s + 1], t - s));
    if (q) line([q, p], `rgba(${C[c]},${(1 - i / N) * .95})`, (big ? 3.4 : 1.9) * (1 - i / N * .6));
    q = p;
  }
  if (q && k <= n) { orb(c, q[0], q[1], big ? 30 : 13, 1); g.fillStyle = `rgb(${dark ? '255,255,255' : C[c]})`; g.beginPath(); g.arc(q[0], q[1], big ? 5 : 2, 0, 7); g.fill(); }
}
function draw() {
  sy = Math.sin(cam.yaw); cy = Math.cos(cam.yaw); sp = Math.sin(cam.pitch); cp = Math.cos(cam.pitch);
  fit(); g.clearRect(0, 0, W, H); g.globalCompositeOperation = 'source-over';
  const c0 = project([-210, 0, 0]), wash = g.createRadialGradient(c0[0], c0[1], 0, c0[0], c0[1], Math.max(W, H) * .55);
  wash.addColorStop(0, `rgba(${C.mem},${dark ? .13 : .05})`); wash.addColorStop(.5, `rgba(${C.disk},${dark ? .035 : .012})`); wash.addColorStop(1, `rgba(${C.mem},0)`);
  g.fillStyle = wash; g.fillRect(0, 0, W, H);
  for (const d of dust) { const p = project(d); g.fillStyle = `rgba(${C.w},${dark ? .34 : .2})`; g.fillRect(p[0], p[1], d[3], d[3]); }

  /* planes, from the ground up */
  [5, 4, 6, 3, 2, 1, 0].forEach(i => {
    const [, x, y, w, d] = PLANES[i], far = i === 6, c = i === 4 ? 'disk' : far ? 'plan' : 'mem';
    const at = (u, v) => project([x + u * w / 2, y, v * d / 2]), box = [at(-1, -1), at(1, -1), at(1, 1), at(-1, 1)];
    const f = g.createLinearGradient(box[0][0], box[0][1], box[2][0], box[2][1]);
    f.addColorStop(0, `rgba(${C[c]},${dark ? .02 : .03})`); f.addColorStop(1, `rgba(${C[c]},${dark ? .13 : .1})`);
    g.beginPath(); box.forEach((p, n) => n ? g.lineTo(p[0], p[1]) : g.moveTo(p[0], p[1])); g.closePath();
    g.fillStyle = `rgba(${C.bg},.45)`; g.fill(); g.fillStyle = f; g.fill();
    const nx = Math.round(w / 52), nz = Math.round(d / 52), thin = `rgba(${C[c]},${dark ? .085 : .1})`;
    for (let n = 1; n < nx; n++) line([at(n / nx * 2 - 1, -1), at(n / nx * 2 - 1, 1)], thin, 1);
    for (let n = 1; n < nz; n++) line([at(-1, n / nz * 2 - 1), at(1, n / nz * 2 - 1)], thin, 1);
    line([...box, box[0]], `rgba(${C[c]},${dark ? .42 : .45})`, 1, far ? [7, 6] : null);
    /* bright corners, and a slow scan across the plane */
    const e = 24;
    [[-1, -1], [1, -1], [1, 1], [-1, 1]].forEach(([u, v]) => line([at(u - u * e / w * 2, v), at(u, v), at(u, v - v * e / d * 2)], `rgba(${C[c]},.95)`, 1.6));
    if (!far) { const s = ((clock * .11 + i * .17) % 1.5) * 2 - 1; if (s < 1) line([at(s, -1), at(s, 1)], `rgba(${C[c]},${.3 * (1 - s * s)})`, 1.4); }
    const t = at(-1, 1); planeT[i].style.transform = `translate(${t[0]}px,${t[1]}px)`;
  });

  const pick = hover || null, pals = pick ? near(pick) : null, path = tour ? tour.steps.slice(0, at + 1).map(s => s[0]) : null;
  const on = id => pick ? id === pick || pals.includes(id) : path ? path.includes(id) : true;
  if (dark) g.globalCompositeOperation = 'lighter';
  for (const [a, b, kind] of EDGES) {
    const hot = pick ? a === pick || b === pick : false, c = kind === 'plan' ? 'plan' : hot ? AT[a === pick ? b : a][4] : AT[b][4] === 'w' ? 'mem' : AT[b][4];
    const al = hot ? .95 : pick || path ? .1 : kind === 'plan' ? .32 : .34;
    line(curve(a, b), `rgba(${C[c]},${al})`, hot ? 1.8 : 1.1, kind === 'plan' ? [5, 6] : null);
  }
  if (path) for (let i = 1; i < path.length; i++) if (path[i] !== path[i - 1]) line(curve(path[i - 1], path[i]), `rgba(${C[AT[path[i]][4]]},.75)`, 2);
  if (pick) EDGES.forEach(([a, b, kind], i) => { if (kind !== 'plan' && (a === pick || b === pick)) packet([a, b], (clock * .8 + i * .37) % 1.5, AT[b][4]); });
  else if (!path) ROUTES.forEach(([r, c], i) => { const n = r.length + 1.2; for (let j = 0; j < 2; j++) packet(r, (clock * .62 + i * 1.31 + j * n / 2) % n, c); });

  /* nodes */
  const now2 = path && path[path.length - 1], drawn = order.map(id => [id, project(pos[id])]).sort((a, b) => a[1][2] - b[1][2]);
  for (const [id, p] of drawn) {
    const [pl, x, z, r0, c] = AT[id], r = r0 * Math.min(p[2], 2.2) * (small() ? 1.5 : 1.02), full = on(id), main = id === pick || id === now2, a = full ? 1 : .22;
    const foot = project([PLANES[pl][1] + x, PLANES[pl][2], z]);
    line([p, foot], `rgba(${C[c]},${.55 * a})`, 1);
    g.beginPath(); g.setLineDash([]); g.ellipse(foot[0], foot[1], r * .8, r * .8 * Math.sin(cam.pitch), 0, 0, 7); g.strokeStyle = `rgba(${C[c]},${.5 * a})`; g.stroke();
    const beat = 1 + .07 * Math.sin(clock * 1.7 + x);
    orb(c, p[0], p[1], r * (main ? 4.4 : 3) * beat, (c === 'plan' ? .35 : .85) * a);
    g.save(); g.translate(p[0], p[1]);
    g.globalCompositeOperation = 'source-over'; g.fillStyle = `rgba(${C.bg},.8)`; g.beginPath(); g.arc(0, 0, r * .78, 0, 7); g.fill();
    if (dark) g.globalCompositeOperation = 'lighter';
    g.strokeStyle = `rgba(${C[c]},${a})`; g.lineWidth = main ? 2.4 : 1.5; g.setLineDash(c === 'plan' ? [3, 4] : []); g.beginPath(); g.arc(0, 0, r * .78, 0, 7); g.stroke();
    if (c !== 'plan') { g.fillStyle = `rgba(${C[c]},${(main ? 1 : .8) * a})`; g.beginPath(); g.arc(0, 0, r * .3 * beat, 0, 7); g.fill(); }
    /* two arcs that circle it */
    g.rotate(clock * (.35 + r0 * .012) * (x < 0 ? 1 : -1) + x); g.lineWidth = 1; g.setLineDash([]); g.strokeStyle = `rgba(${C[c]},${.7 * a})`;
    for (const s of [0, Math.PI]) { g.beginPath(); g.arc(0, 0, r * 1.18, s, s + (main ? 2.4 : 1.1)); g.stroke(); }
    g.restore();
    const b = nodeOf[id]; b.style.transform = `translate(${p[0]}px,${p[1]}px)`; b.style.setProperty('--r', r * 1.25 + 'px');
    b.classList.toggle('dim', !full);
  }
  if (path) { const f = tourFrom && tourFrom !== now2 ? tourFrom : null; if (f) packet([f, now2], Math.min(1, (clock - tourT) / .8), AT[now2][4], true); }
  if (frames++ % 8 === 0) declutter(drawn, pick || now2);
}
/* when two names would cross, the one further away steps back */
function declutter(drawn, first) {
  const kept = [];
  [...drawn].sort((a, b) => (b[0] === first) - (a[0] === first) || b[1][2] - a[1][2]).forEach(([id, p]) => {
    const b = nodeOf[id], w = (b.w = b.w || b.firstChild.offsetWidth) / 2 + 3, r = AT[id][3] * p[2] * 1.25, box = [p[0] - w, p[1] + r, p[0] + w, p[1] + r + 19];
    const hit = kept.some(k => box[0] < k[2] && box[2] > k[0] && box[1] < k[3] && box[3] > k[1]);
    b.classList.toggle('mute', hit); if (!hit) kept.push(box);
  });
}
function frame(t) {
  raf = 0;
  const dt = Math.min(.05, (t - last) / 1000 || 0); last = t;
  if (!calm.matches) clock += dt;
  const e = calm.matches ? 1 : 1 - Math.exp(-dt * (diving ? 7 : 3.4));
  const sway = calm.matches || drag ? 0 : Math.sin(clock * .22) * .09;
  for (const k of ['x', 'y', 'z', 'zoom']) cam[k] += (aim[k] - cam[k]) * e;
  cam.yaw += (aim.yaw + sway + px * .05 - cam.yaw) * (drag ? .35 : e); cam.pitch += (aim.pitch + py * .03 - cam.pitch) * (drag ? .35 : e);
  draw();
  if (running()) raf = requestAnimationFrame(frame);
}
const running = () => seen && !document.hidden && !stage.classList.contains('is-open') && (!calm.matches || drag);
/* with reduced motion the map only redraws when something changes */
function wake() { if (!raf && W && !stage.classList.contains('is-open')) { raf = requestAnimationFrame(frame); } }
new ResizeObserver(() => { if (map.clientWidth) { size(); order.forEach(id => { nodeOf[id].w = 0; }); wake(); } }).observe(map);
new IntersectionObserver(e => { seen = e[e.length - 1].isIntersecting; wake(); }).observe(stage);
document.addEventListener('visibilitychange', wake);
if (document.fonts) document.fonts.ready.then(() => order.forEach(id => { nodeOf[id].w = 0; }));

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
function around(id) {
  const ins = EDGES.filter(e => e[1] === id), outs = EDGES.filter(e => e[0] === id), rows = Math.max(ins.length, outs.length, 2), h = rows * 34 + 16, my = h / 2;
  const side = (list, left) => list.map((e, i) => {
    const o = left ? e[0] : e[1], y = my + (i - (list.length - 1) / 2) * 34, x = left ? 150 : 370, ex = left ? 224 : 296, plan = e[2] === 'plan', c = AT[o][4];
    const d = left ? `M${x + 9} ${y}C${x + 45} ${y} ${ex - 35} ${my} ${ex} ${my}` : `M${ex} ${my}C${ex + 35} ${my} ${x - 45} ${y} ${x - 9} ${y}`;
    return `<path d="${d}" class="e ${plan ? 'plan' : ''}"/>` + (plan || calm.matches ? '' : `<circle r="2.6" class="p"><animateMotion dur="1.9s" begin="-${(i * .47 + (left ? 0 : .9)).toFixed(2)}s" repeatCount="indefinite" path="${d}"/></circle>`) +
      `<g class="nb c-${c}" data-id="${o}" role="button" tabindex="0"><rect x="${left ? 0 : 356}" y="${y - 16}" width="164" height="32" class="hit"/><circle cx="${x}" cy="${y}" r="7"/><text x="${left ? x - 15 : x + 15}" y="${y + 4.5}" text-anchor="${left ? 'end' : 'start'}">${esc(P[o].name.split(',')[0])}</text></g>`;
  }).join('');
  return `<svg class="around" viewBox="-16 0 552 ${h}" role="group" aria-label="What ${esc(P[id].name)} is connected to">${side(ins, true)}${side(outs, false)}<g class="me c-${AT[id][4]}"><circle cx="260" cy="${my}" r="32" class="halo"/><circle cx="260" cy="${my}" r="20"/><circle cx="260" cy="${my}" r="7" class="core"/></g></svg>`;
}
function detail(id) {
  const p = P[id], i = order.indexOf(id), prev = order[(i + order.length - 1) % order.length], next = order[(i + 1) % order.length];
  return `<div class="crumb"><button class="btn" type="button" data-back>← Whole map</button><span>${esc(p.layer)}</span><span class="sp"></span><span class="pstat ${p.status}">${STATUS[p.status]}</span></div>` +
    `<div class="top"><div><h2 tabindex="-1">${esc(p.name)}</h2><p class="one">${esc(p.line)}</p></div>${around(id)}</div>` +
    `<figure><div class="scroll"><svg class="draw" viewBox="0 0 960 ${p.h}" role="img" aria-label="${esc(p.cap)}">${p.draw()}</svg></div><figcaption>${esc(p.cap)}</figcaption></figure>` +
    `<div class="cols"><div><h3>How it works</h3><ol>${p.steps.map(s => `<li>${esc(s)}</li>`).join('')}</ol></div><div><h3>Why it’s like this</h3><p>${esc(p.why)}</p></div>` +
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
const lookAt = (id, zoom) => { const p = pos[id]; Object.assign(aim, { x: p[0], y: p[1], z: p[2], zoom }); };
let away = 0;
function show(id, opts) {
  if (id && !P[id]) id = null;
  if (id === now) return;
  const was = now, quick = calm.matches || (opts && opts.first); now = id;
  clearTimeout(diving); diving = 0; point(null);
  if (id) {
    if (!was) away = scrollY;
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
    goHome(); wake();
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
  tourFrom = from || null; tourT = clock; lookAt(id, small() ? 1.5 : 1.45); wake();
  tourBox.innerHTML = `<div aria-live="polite"><span class="w">${esc(tour.name)} · ${at + 1} of ${tour.steps.length} · ${esc(P[id].name)}</span><p>${esc(words)}</p></div>` +
    `<div class="c"><button class="btn" data-t="look">Look inside</button><button class="btn" data-t="prev" ${at ? '' : 'disabled'}>Back</button><button class="btn primary" data-t="next">${at + 1 < tour.steps.length ? 'Next' : 'Done'}</button><button class="btn" data-t="end" aria-label="End the tour">✕</button></div>`;
}
function startTour(id) {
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
  tour = null; stage.parentNode.classList.remove('touring'); map.classList.remove('touring'); tourBox.hidden = true; goHome(); wake();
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
list.innerHTML = tours.map(t => `<button class="btn" type="button" data-tour="${t.id}">${esc(t.name)}</button>`).join('');
list.addEventListener('click', e => { const b = e.target.closest('[data-tour]'); if (b) startTour(b.dataset.tour); });

const first = fromHash();
if (first) show(first, { quiet: true, first: true });
})();
