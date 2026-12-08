/* youdaheDB interactive lab: a faithful in-browser model of the engine's
 * algorithms (same record format and checksums, same bloom hash and probe
 * rule, sparse blocks, manifest edits, log segments). It counts costs
 * exactly; it never reports timings. Measured numbers live in MEASURED. */
(function () {
'use strict';

// ── measured results (from real runs; see README#benchmarks and the tests) ──
var MEASURED = {
  bench: {
    machine: 'Apple M5 MacBook Air · 16 GB · internal SSD · 1 client',
    workloads: {
      zipf95: { label: '95% reads · zipfian', rows: {
        ydb:      { name: 'youdaheDB (embedded, fsync every write)', ops: 6254, rp50: 1.5, rp99: 3.8, wp50: 3000, wp99: 5000, durable: true },
        always:   { name: 'Networked server, fsync every write', ops: 2740, rp50: 131, rp99: 331, wp50: 4100, wp99: 11100, durable: true },
        everysec: { name: 'Networked server, fsync once per second', ops: 15914, rp50: 63, rp99: 74, wp50: 65, wp99: 77, durable: false, note: 'measured on the 50% workload' } } },
      unif50: { label: '50% reads · uniform', rows: {
        ydb:      { name: 'youdaheDB (embedded, fsync every write)', ops: 610, rp50: 2.5, rp99: 8.1, wp50: 3000, wp99: 5000, durable: true },
        always:   { name: 'Networked server, fsync every write', ops: 441, rp50: 242, rp99: 683, wp50: 3800, wp99: 15000, durable: true },
        everysec: { name: 'Networked server, fsync once per second', ops: 15914, rp50: 63, rp99: 74, wp50: 65, wp99: 77, durable: false } } }
    }
  },
  integrity: { injected: 8212, detected: 8212, untouched: 8212,
    what: 'every byte of a WAL segment flipped with masks 0x01 and 0xFF; each corrupted file opened once' },
  index: { keys: 10000, sparse: 7585, dense: 410000, blocks: 185 },
  crash: window.YDB_CRASH || null
};

var $ = function (id) { return document.getElementById(id); };
function esc(s) { return String(s).replace(/[&<>"]/g, function (c) { return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]; }); }
function fmt(n) { return n >= 1e6 ? (n / 1e6).toFixed(1) + 'M' : n >= 1e4 ? Math.round(n / 1e3) + 'k' : n.toLocaleString(); }
function us(v) { return v >= 1000 ? (v / 1000).toFixed(1) + ' ms' : v + ' µs'; }

// ── exact primitives, matching src/record.rs and src/bloom.rs ──
var CRC_T = (function () { var t = [], c; for (var n = 0; n < 256; n++) { c = n; for (var k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; t[n] = c >>> 0; } return t; })();
function crc32(bytes) { var c = 0xffffffff; for (var i = 0; i < bytes.length; i++) c = CRC_T[(c ^ bytes[i]) & 255] ^ (c >>> 8); return (c ^ 0xffffffff) >>> 0; }
function le32(n) { return [n & 255, (n >>> 8) & 255, (n >>> 16) & 255, (n >>> 24) & 255]; }
function rd32(b, i) { return (b[i] | (b[i + 1] << 8) | (b[i + 2] << 16) | (b[i + 3] << 24)) >>> 0; }
function saltedCrc(salt, bytes) { return crc32(le32(salt).concat(bytes)); }
var enc = new TextEncoder();
var TOMBSTONE = 0xffffffff;
function encodeRecord(salt, key, value) {
  var k = Array.from(enc.encode(key)), v = value == null ? [] : Array.from(enc.encode(value));
  var body = k.concat(v);
  var head = le32(k.length).concat(le32(value == null ? TOMBSTONE : v.length), le32(saltedCrc(salt, body)));
  return le32(saltedCrc(salt, head)).concat(head, body);
}
var M64 = (1n << 64n) - 1n;
function fnv1a(bytes) { var h = 0xcbf29ce484222325n; for (var i = 0; i < bytes.length; i++) { h ^= BigInt(bytes[i]); h = (h * 0x100000001b3n) & M64; } return h; }
function splitmix(z) { z = (z + 0x9e3779b97f4a7c15n) & M64; z = ((z ^ (z >> 30n)) * 0xbf58476d1ce4e5b9n) & M64; z = ((z ^ (z >> 27n)) * 0x94d049bb133111ebn) & M64; return z ^ (z >> 31n); }
function keyHash(key) { return splitmix(fnv1a(enc.encode(key))); }
function probes(key, m, k) {
  var h1 = keyHash(key), h2 = splitmix(h1) | 1n, out = [];
  for (var i = 0n; i < BigInt(k); i++) out.push(Number(((h1 + i * h2) & M64) % BigInt(m)));
  return out;
}
function Bloom(n, bpk) {
  var bits = Math.max(64, n * bpk); bits = Math.ceil(bits / 8) * 8;
  this.m = bits; this.k = Math.min(30, Math.max(1, Math.round(bpk * Math.LN2))); this.bits = new Uint8Array(bits);
}
Bloom.prototype.insert = function (key) { var b = this.bits; probes(key, this.m, this.k).forEach(function (p) { b[p] = 1; }); };
Bloom.prototype.may = function (key) { var b = this.bits; return probes(key, this.m, this.k).every(function (p) { return b[p]; }); };

// ── the engine model ──
var MEM_LIMIT = 6;      // entries before an automatic flush (scaled down to watch it happen)
var SEG_RECORDS = 4;    // records per log segment before rotating (engine: 1 MiB)
var BLOCK_RECORDS = 3;  // records per block (engine: ~4 KiB)
var BPK = 10;

var E;
function reset() {
  E = { mem: new Map(), segs: [{ seq: 0, recs: [] }], ssts: [], manifest: ['(new manifest: no live files)'],
        next: 0, log: 0, salt: 0x5eed1234, counters: { fsyncs: 0, diskReads: 0, bloomRejects: 0, acked: 0 } };
}
function curSeg() { return E.segs[E.segs.length - 1]; }
function rotate() { E.segs.push({ seq: curSeg().seq + 1, recs: [] }); }

function put(key, value, trace) {
  if (curSeg().recs.length >= SEG_RECORDS) { rotate(); trace.push(['log', 'segment full → rotate to wal-' + pad(curSeg().seq) + '.log']); }
  var rec = encodeRecord(E.salt, key, value);
  curSeg().recs.push({ key: key, value: value, len: rec.length });
  E.counters.fsyncs++; E.counters.acked++;
  trace.push(['disk', 'append ' + rec.length + ' B to wal-' + pad(curSeg().seq) + '.log, fsync']);
  trace.push(['ok', 'acknowledged: the write is on disk']);
  E.mem.set(key, value);
  trace.push(['mem', 'memtable ' + (value == null ? 'tombstone ' : 'set ') + key]);
  if (E.mem.size >= MEM_LIMIT) flush(trace);
}
function flush(trace) {
  if (!E.mem.size) { trace.push(['mem', 'memtable empty, nothing to flush']); return; }
  var entries = Array.from(E.mem.entries()).sort(function (a, b) { return a[0] < b[0] ? -1 : 1; });
  var id = E.next, bloom = new Bloom(entries.length, BPK);
  entries.forEach(function (e) { bloom.insert(e[0]); });
  var index = []; for (var i = 0; i < entries.length; i += BLOCK_RECORDS) index.push([entries[i][0], i]);
  E.ssts.unshift({ id: id, entries: entries, bloom: bloom, index: index });
  trace.push(['disk', 'write sst-' + pad(id) + '.sst: ' + entries.length + ' records, ' + index.length + ' blocks, bloom ' + bloom.m + ' bits (k=' + bloom.k + '), fsync, rename']);
  rotate();
  E.next = id + 1; E.log = curSeg().seq;
  E.manifest.push('add ' + id + ';next ' + E.next + ';log ' + E.log);
  E.counters.fsyncs += 2;
  trace.push(['commit', 'manifest append "add ' + id + ';next ' + E.next + ';log ' + E.log + '", fsync: the flush is now real']);
  var gone = E.segs.filter(function (s) { return s.seq < E.log; }).map(function (s) { return 'wal-' + pad(s.seq); });
  E.segs = E.segs.filter(function (s) { return s.seq >= E.log; });
  E.mem.clear();
  trace.push(['log', 'deleted ' + (gone.join(', ') || 'no segments') + ': everything in them is in sst-' + pad(id)]);
}
function get(key, trace) {
  if (E.mem.has(key)) {
    var v = E.mem.get(key);
    trace.push(['mem', 'memtable hit, 0 disk reads']);
    return v == null ? 'deleted' : v;
  }
  trace.push(['mem', 'not in memtable']);
  for (var i = 0; i < E.ssts.length; i++) {
    var t = E.ssts[i], name = 'sst-' + pad(t.id);
    if (!t.bloom.may(key)) { E.counters.bloomRejects++; trace.push(['skip', name + ': bloom says definitely not here, skipped with 0 disk reads']); continue; }
    var lo = 0, hi = t.index.length; while (lo < hi) { var mid = (lo + hi) >> 1; if (t.index[mid][0] <= key) lo = mid + 1; else hi = mid; }
    if (lo === 0) { trace.push(['skip', name + ': bloom maybe, but key sorts before the first block']); continue; }
    var b = lo - 1, start = t.index[b][1], end = b + 1 < t.index.length ? t.index[b + 1][1] : t.entries.length;
    E.counters.diskReads++;
    trace.push(['disk', name + ': bloom maybe → sparse index picks block ' + b + ' (first key "' + t.index[b][0] + '") → 1 read of ' + (end - start) + ' records, checksums verified']);
    for (var j = start; j < end; j++) if (t.entries[j][0] === key) {
      var val = t.entries[j][1];
      trace.push(['ok', val == null ? 'tombstone found: the key is deleted, search stops' : 'found in ' + name]);
      return val == null ? 'deleted' : val;
    }
    trace.push(['skip', name + ': false positive, not in the block; on to the next file']);
  }
  trace.push(['ok', 'not found anywhere']);
  return null;
}
function compact(trace) {
  if (E.ssts.length < 2) { trace.push(['mem', 'fewer than 2 data files, nothing to merge']); return; }
  var merged = new Map();
  E.ssts.slice().reverse().forEach(function (t) { t.entries.forEach(function (e) { merged.set(e[0], e[1]); }); });
  var dropped = 0, live = [];
  Array.from(merged.entries()).sort(function (a, b) { return a[0] < b[0] ? -1 : 1; }).forEach(function (e) { if (e[1] == null) dropped++; else live.push(e); });
  var olds = E.ssts.map(function (t) { return t.id; }), id = E.next;
  E.next = id + 1;
  if (live.length) {
    var bloom = new Bloom(live.length, BPK); live.forEach(function (e) { bloom.insert(e[0]); });
    var index = []; for (var i = 0; i < live.length; i += BLOCK_RECORDS) index.push([live[i][0], i]);
    E.ssts = [{ id: id, entries: live, bloom: bloom, index: index }];
  } else E.ssts = [];
  E.manifest.push((live.length ? 'add ' + id + ';' : '') + 'del ' + olds.join(',') + ';next ' + E.next);
  E.counters.fsyncs += 2;
  trace.push(['disk', 'merge ' + olds.length + ' files → ' + (live.length ? 'sst-' + pad(id) + ', ' + live.length + ' records' : 'nothing left') + ', newest value of each key wins']);
  trace.push(['ok', dropped + ' tombstone(s) dropped: no older file left for them to hide']);
  trace.push(['commit', 'one manifest edit swaps the whole set atomically, then old files are unlinked']);
}
function pad(n) { return String(n).padStart(6, '0'); }

// ── Lab UI ──
var lastPath = [];
function run(cmd) {
  var trace = [], parts = cmd.trim().split(/\s+/), op = (parts[0] || '').toLowerCase(), key = parts[1], before = Object.assign({}, E.counters), result = '';
  if (op === 'put' && key) { put(key, parts.slice(2).join(' ') || 'v', trace); result = 'OK'; }
  else if ((op === 'del' || op === 'delete') && key) { put(key, null, trace); result = 'OK (tombstone)'; }
  else if (op === 'get' && key) { var v = get(key, trace); result = v == null ? '(not found)' : v === 'deleted' ? '(deleted)' : '"' + v + '"'; }
  else if (op === 'flush') { flush(trace); result = 'flushed'; }
  else if (op === 'compact') { compact(trace); result = 'compacted'; }
  else if (op === 'scan') {
    var seen = new Map(); E.ssts.slice().reverse().forEach(function (t) { t.entries.forEach(function (e) { seen.set(e[0], e[1]); }); });
    E.mem.forEach(function (v, k) { seen.set(k, v); });
    var rows = Array.from(seen.entries()).filter(function (e) { return e[1] != null && (!key || e[0].indexOf(key) === 0); }).sort();
    trace.push(['mem', 'merge iterator over memtable + ' + E.ssts.length + ' file(s), newest wins, tombstones hidden']);
    result = rows.length ? rows.map(function (e) { return e[0] + '=' + e[1]; }).join('  ') : '(empty)';
  } else { result = 'commands: put k v · get k · del k · scan prefix · flush · compact'; }
  var d = {}; Object.keys(E.counters).forEach(function (k) { d[k] = E.counters[k] - before[k]; });
  render(cmd, result, trace, d);
}
function render(cmd, result, trace, d) {
  $('lab-out').innerHTML = '<div class="lab-cmd mono">› ' + esc(cmd) + '</div><div class="lab-res mono">' + esc(result) + '</div>' +
    trace.map(function (t) { return '<div class="lab-step ' + t[0] + '"><i></i>' + esc(t[1]) + '</div>'; }).join('');
  $('lab-cost').innerHTML = [
    ['fsyncs', d.fsyncs], ['disk block reads', d.diskReads], ['files skipped by bloom', d.bloomRejects], ['network round trips', 0]
  ].map(function (c) { return '<div><b class="mono">' + c[1] + '</b><span>' + c[0] + '</span></div>'; }).join('');
  var op = cmd.trim().split(/\s+/)[0];
  var isWrite = op === 'put' || op === 'del', isRead = op === 'get';
  if ($('lab-base')) $('lab-base').innerHTML = isWrite ?
    row('network round trips', '1', '0') + row('fsync before ack', 'every write: yes · once/sec: no', 'yes') + row('durable when acknowledged', 'every write: yes · once/sec: up to ~1 s at risk', 'yes') :
    isRead ? row('network round trips', '1', '0') + row('measured median read', '131 µs', '1.5 µs') + row('disk reads for this lookup', 'an index probe per file checked', d.diskReads ? d.diskReads + ' block read' + (d.diskReads > 1 ? 's' : '') : (d.bloomRejects ? 'none: ruled out in memory' : 'none: served from memory')) :
    row('server to operate', 'yes', 'no') + row('state changes atomic', 'varies', 'one manifest append');
  function row(a, b, c) { return '<tr><td>' + a + '</td><td>' + b + '</td><td class="y">' + c + '</td></tr>'; }
  drawState();
}
function drawState() {
  $('lab-segs').innerHTML = E.segs.map(function (s) {
    return '<div class="lab-item"><b class="mono">wal-' + pad(s.seq) + '.log</b><span>' + s.recs.length + '/' + SEG_RECORDS + ' records · ' +
      s.recs.reduce(function (a, r) { return a + r.len; }, 16) + ' B</span></div>';
  }).join('');
  var mem = Array.from(E.mem.entries()).sort();
  $('lab-mem').innerHTML = mem.length ? mem.map(function (e) { return '<div class="lab-item"><b class="mono">' + esc(e[0]) + '</b><span>' + (e[1] == null ? 'tombstone' : esc(e[1])) + '</span></div>'; }).join('') +
    '<div class="lab-meter"><i style="width:' + (mem.length / MEM_LIMIT * 100) + '%"></i></div><span class="lab-note">' + mem.length + '/' + MEM_LIMIT + ' before flush</span>' : '<span class="lab-note">empty</span>';
  $('lab-ssts').innerHTML = E.ssts.length ? E.ssts.map(function (t) {
    return '<div class="lab-item"><b class="mono">sst-' + pad(t.id) + '.sst</b><span>' + t.entries.length + ' records · ' + t.index.length + ' blocks · bloom ' + t.bloom.m + ' bits</span>' +
      '<div class="lab-blocks">' + t.index.map(function (ix) { return '<em title="block starts at ' + esc(ix[0]) + '">' + esc(ix[0]) + '</em>'; }).join('') + '</div></div>';
  }).join('') : '<span class="lab-note">none yet</span>';
  $('lab-man').innerHTML = E.manifest.slice(-6).map(function (m) { return '<div class="lab-edit mono">' + esc(m) + '</div>'; }).join('');
}
function initLab() {
  if (!$('lab')) return;
  reset();
  var seq = 0;
  var actions = {
    write: function () { run('put user:' + (++seq) + ' ' + ['ada', 'linus', 'grace', 'ken', 'barbara', 'dennis'][seq % 6]); },
    readmem: function () { var k = Array.from(E.mem.keys()).pop(); if (!k) { actions.write(); k = Array.from(E.mem.keys()).pop(); } run('get ' + k); },
    readdisk: function () { if (!E.ssts.length) { for (var i = 0; i < MEM_LIMIT; i++) actions.write(); } var t = E.ssts[E.ssts.length - 1]; run('get ' + t.entries[t.entries.length - 1][0]); },
    miss: function () { if (E.ssts.length < 2) { for (var i = 0; i < MEM_LIMIT * 2; i++) actions.write(); } run('get user:does-not-exist'); },
    fill: function () { var n = MEM_LIMIT - E.mem.size; for (var i = 0; i < n - 1; i++) actions.write(); actions.write(); },
    del: function () { var k = 'user:' + Math.max(1, seq - 2); run('del ' + k); },
    compact: function () { run('compact'); },
    reset: function () { reset(); seq = 0; $('lab-out').innerHTML = '<div class="lab-note">Fresh database. Try an action.</div>'; $('lab-cost').innerHTML = ''; if ($('lab-base')) $('lab-base').innerHTML = ''; drawState(); },
    crash: function () { location.hash = '#crash-lab'; }
  };
  document.querySelectorAll('[data-lab]').forEach(function (b) { b.onclick = function () { actions[b.dataset.lab](); }; });
  $('lab-form').onsubmit = function (e) { e.preventDefault(); var v = $('lab-in').value; if (v.trim()) run(v); $('lab-in').value = ''; };
  actions.reset();
}

// ── Mechanisms: bloom explorer ──
function initBloom() {
  if (!$('bl-key')) return;
  function draw() {
    var bpk = +$('bl-bpk').value, n = +$('bl-n').value, key = $('bl-key').value || ' ';
    var k = Math.min(30, Math.max(1, Math.round(bpk * Math.LN2))), m = Math.max(64, n * bpk);
    var fpr = Math.pow(1 - Math.exp(-k * n / m), k);
    var demo = new Bloom(n, bpk); for (var i = 0; i < n; i++) demo.insert('key' + i);
    var hit = probes(key, demo.m, demo.k), inSet = demo.may(key);
    $('bl-bpk-v').textContent = bpk + ' bits/key'; $('bl-n-v').textContent = n + ' keys';
    $('bl-grid').innerHTML = Array.from(demo.bits).map(function (b, i) { return '<i class="' + (b ? 'on' : '') + (hit.indexOf(i) >= 0 ? ' probe' : '') + '"></i>'; }).join('');
    $('bl-out').innerHTML =
      '<div><b class="mono">k = ' + k + '</b><span>probes per key (round(bits/key · ln 2))</span></div>' +
      '<div><b class="mono">m = ' + demo.m + '</b><span>bits in this filter</span></div>' +
      '<div><b class="mono">' + (fpr * 100).toFixed(2) + '%</b><span>false positives: (1 − e<sup>−kn/m</sup>)<sup>k</sup></span></div>' +
      '<div><b class="mono">' + (inSet ? 'maybe' : 'no') + '</b><span>"' + esc(key) + '": ' + (inSet ? 'all ' + k + ' probed bits set, read the file' : 'a probed bit is 0, skip the file') + '</span></div>';
  }
  ['bl-bpk', 'bl-n', 'bl-key'].forEach(function (id) { $(id).oninput = draw; });
  draw();
}
// ── Mechanisms: sparse index ──
function initSparse() {
  if (!$('sp-keys')) return;
  function draw() {
    var keys = Math.round(Math.pow(10, +$('sp-keys').value)), val = +$('sp-val').value, keyLen = 9, rec = 16 + keyLen + val;
    var perBlock = Math.max(1, Math.ceil(4096 / rec)), blocks = Math.ceil(keys / perBlock);
    var entry = keyLen + 32, sparse = blocks * entry, dense = keys * entry;
    $('sp-keys-v').textContent = fmt(keys) + ' keys'; $('sp-val-v').textContent = val + ' B values';
    $('sp-out').innerHTML =
      '<div><b class="mono">' + fmt(blocks) + '</b><span>blocks of ~4 KiB (' + perBlock + ' records each)</span></div>' +
      '<div><b class="mono">' + bytes(sparse) + '</b><span>sparse index in memory</span></div>' +
      '<div><b class="mono">' + bytes(dense) + '</b><span>one entry per key</span></div>' +
      '<div><b class="mono">' + Math.round(dense / sparse) + '&times;</b><span>less memory · 1 block read per lookup</span></div>';
    $('sp-bar-s').style.width = Math.max(0.5, sparse / dense * 100) + '%';
  }
  function bytes(b) { return b >= 1 << 30 ? (b / (1 << 30)).toFixed(1) + ' GB' : b >= 1 << 20 ? (b / (1 << 20)).toFixed(1) + ' MB' : b >= 1024 ? (b / 1024).toFixed(1) + ' KB' : b + ' B'; }
  ['sp-keys', 'sp-val'].forEach(function (id) { $(id).oninput = draw; });
  draw();
}
// ── Mechanisms: leveled compaction (roadmap simulation) ──
function initLeveled() {
  if (!$('lv-data')) return;
  function draw() {
    var flushes = +$('lv-data').value, F = 4; // MiB per flush
    // full merge after every 4 flushes rewrites all data so far
    var full = 0, have = 0; for (var i = 1; i <= flushes; i++) { have += F; if (i % 4 === 0) full += have; }
    // leveled, fanout 10: each byte is rewritten about fanout/2 times per level it passes through
    var total = flushes * F, levels = Math.max(1, Math.ceil(Math.log(Math.max(total / (4 * F), 1)) / Math.log(10)) + 1);
    var leveled = total * (1 + levels * 5) - total;
    $('lv-data-v').textContent = fmt(total) + ' MiB written';
    $('lv-out').innerHTML =
      '<div><b class="mono">' + (1 + full / total).toFixed(1) + '&times;</b><span>write amplification, full merge (today)</span></div>' +
      '<div><b class="mono">' + (1 + leveled / total).toFixed(1) + '&times;</b><span>leveled, fanout 10, ' + levels + ' level(s) (estimate)</span></div>' +
      '<div><b class="mono">' + (full > leveled ? 'leveled' : 'full merge') + '</b><span>' + (full > leveled ? 'wins: full-merge cost grows with all data written' : 'wins at this size: leveled pays a fixed per-level cost') + '</span></div>';
  }
  $('lv-data').oninput = draw; draw();
}
function initTabs() {
  document.querySelectorAll('.mtabs button').forEach(function (b) {
    b.onclick = function () {
      document.querySelectorAll('.mtabs button').forEach(function (x) { x.classList.toggle('on', x === b); });
      document.querySelectorAll('.mpane').forEach(function (p) { p.hidden = p.id !== b.dataset.pane; });
    };
  });
}

// ── Crash lab ──
var KILLS = [
  { id: 'pre', label: 'Before fsync', steps: ['The record is in the page cache, not on disk.', 'The process dies; the caller never got an acknowledgement.', 'Restart: the write may or may not be there. It was never promised.'], ydb: 0, base: 'not acknowledged either' },
  { id: 'preack', label: 'After fsync, before ack', steps: ['The record is on disk.', 'The process dies before replying.', 'Restart: replay finds the record, so it is kept.'], ydb: 0, base: 'once/sec: the record may still be in memory · up to ~1 s of acknowledged writes lost' },
  { id: 'torn', label: 'Mid-record write', steps: ['Half a record reached disk.', 'Restart: the newest segment ends in a record whose head_crc fails and nothing intact follows.', 'It is a torn tail: cut off. That write was never acknowledged.'], ydb: 0, base: 'once/sec: everything since the last sync is at risk' },
  { id: 'flush', label: 'Mid-flush', steps: ['A new data file was written and renamed, but the manifest edit did not land.', 'Restart: the file is numbered at or past "next", so it is adopted; its data is also still in the log.', 'Nothing lost, nothing duplicated in effect.'], ydb: 0, base: 'depends on engine' },
  { id: 'cleanup', label: 'After commit, before cleanup', steps: ['The manifest edit committed; old log segments or merged inputs were not deleted yet.', 'Restart: segments below "log" and files below "next" that are not live are leftovers.', 'They are deleted. Nothing stale is replayed.'], ydb: 0, base: 'depends on engine' }
];
function initCrash() {
  if (!$('crash-pts')) return;
  $('crash-pts').innerHTML = KILLS.map(function (k, i) { return '<button class="op" data-kill="' + i + '">' + k.label + '</button>'; }).join('');
  document.querySelectorAll('[data-kill]').forEach(function (b) {
    b.onclick = function () {
      document.querySelectorAll('[data-kill]').forEach(function (x) { x.classList.toggle('on', x === b); });
      var k = KILLS[+b.dataset.kill];
      $('crash-steps').innerHTML = k.steps.map(function (s, i) { return '<div class="lab-step ' + (i === k.steps.length - 1 ? 'ok' : 'disk') + '" style="animation-delay:' + i * 0.25 + 's"><i></i>' + esc(s) + '</div>'; }).join('');
      $('crash-res').innerHTML = '<tr><td>youdaheDB, acknowledged writes lost</td><td class="y">0</td></tr><tr><td>Networked server, fsync once per second</td><td>' + esc(k.base) + '</td></tr>';
    };
  });
  document.querySelector('[data-kill]').click();
  var c = MEASURED.crash;
  $('crash-measured').innerHTML = c ?
    stat(c.cycles, 'kill -9 cycles') + stat(c.acked.toLocaleString(), 'acknowledged writes') + stat(c.recovered.toLocaleString(), 'recovered with the right value') + stat(c.lost, 'lost') :
    '<span class="lab-note">Crash results load from the last recorded run.</span>';
  if (c) $('crash-src').textContent = 'Measured · release build · git ' + c.sha + ' · each cycle SIGKILLs a writer 1.5–3.5 s into a run of 16 KiB writes, reopens, and checks every acknowledged key and value';
}
function stat(v, l) { return '<div><b class="mono">' + v + '</b><span>' + l + '</span></div>'; }

// ── Integrity lab ──
function initIntegrity() {
  if (!$('ig-hex')) return;
  var salt = 0x5eed1234, key = 'user:42', value = 'ada', rec, flipped = -1;
  var parts = [['head_crc', 0, 4], ['key_len', 4, 8], ['val_len', 8, 12], ['body_crc', 12, 16]];
  function build() { rec = encodeRecord(salt, key, value); flipped = -1; draw(); }
  function regionOf(i) { for (var p = 0; p < parts.length; p++) if (i >= parts[p][1] && i < parts[p][2]) return parts[p][0]; return i < 16 + key.length ? 'key' : 'value'; }
  function verdict() {
    if (flipped < 0) return ['ok', 'Intact: both checksums match. The record is returned.'];
    var head = rec.slice(4, 16), headOk = saltedCrc(salt, head) === rd32(rec, 0);
    if (!headOk) return ['bad', 'head_crc fails, so the lengths are not trusted at all. In the newest log segment with nothing intact after it, this is a torn tail and is cut off; anywhere else, open refuses and leaves the file untouched.'];
    var kl = rd32(rec, 4), vl = rd32(rec, 8), body = rec.slice(16, 16 + kl + (vl === TOMBSTONE ? 0 : vl));
    if (saltedCrc(salt, body) !== rd32(rec, 12)) return ['bad', 'body_crc fails: the key or value is damaged. The record is refused, never returned.'];
    return ['bad', 'Caught.'];
  }
  function draw() {
    $('ig-hex').innerHTML = rec.map(function (b, i) {
      return '<button class="hx ' + regionOf(i).replace('_', '') + (i === flipped ? ' flip' : '') + '" data-i="' + i + '" title="' + regionOf(i) + ' · byte ' + i + '">' + b.toString(16).padStart(2, '0') + '</button>';
    }).join('');
    document.querySelectorAll('#ig-hex .hx').forEach(function (b) {
      b.onclick = function () { var i = +b.dataset.i; rec = encodeRecord(salt, key, value); rec[i] ^= 0x01; flipped = i; draw(); };
    });
    var v = verdict();
    $('ig-verdict').className = 'ig-verdict ' + v[0];
    $('ig-verdict').innerHTML = (flipped >= 0 ? '<b>Flipped bit 0 of byte ' + flipped + ' (' + regionOf(flipped) + ').</b> ' : '') + esc(v[1]);
  }
  $('ig-reset').onclick = build;
  build();
  var m = MEASURED.integrity;
  $('ig-measured').innerHTML = stat(fmt(m.injected), 'single-byte corruptions') + stat(fmt(m.detected), 'detected') + stat('100%', 'detection rate') + stat('0', 'files modified on refusal');
}

// ── Performance dashboard ──
function initDash() {
  if (!$('db-wl')) return;
  var wl = 'zipf95', base = 'always';
  function draw() {
    var w = MEASURED.bench.workloads[wl], y = w.rows.ydb, b = w.rows[base];
    var rows = [['Read p50', y.rp50, b.rp50], ['Read p99', y.rp99, b.rp99], ['Write p50', y.wp50, b.wp50], ['Write p99', y.wp99, b.wp99]];
    var max = Math.log10(20000);
    $('db-bars').innerHTML = rows.map(function (r) {
      var wy = Math.max(2, Math.log10(Math.max(r[1], 1)) / max * 100), wb = Math.max(2, Math.log10(Math.max(r[2], 1)) / max * 100);
      return '<div class="dbr"><span class="lbl">' + r[0] + '</span><div class="trk"><i class="ydb" style="width:' + wy + '%"></i><em>' + us(r[1]) + '</em></div>' +
        '<div class="trk"><i class="base" style="width:' + wb + '%"></i><em>' + us(r[2]) + '</em></div></div>';
    }).join('');
    $('db-table').innerHTML = '<tr><th></th><th>youdaheDB</th><th>Baseline</th></tr>' +
      '<tr><td>Throughput</td><td class="y">' + y.ops.toLocaleString() + ' ops/s</td><td>' + b.ops.toLocaleString() + ' ops/s</td></tr>' +
      '<tr><td>Durable when acknowledged</td><td class="y">yes</td><td>' + (b.durable ? 'yes' : 'no: up to ~1 s at risk') + '</td></tr>' +
      '<tr><td>Network round trip per op</td><td class="y">none</td><td>1</td></tr>';
    $('db-note').textContent = 'Baseline: ' + b.name.toLowerCase() + (b.note ? ', ' + b.note : '') + '. ' + MEASURED.bench.machine + '. Bars are log scale.';
    document.dispatchEvent(new CustomEvent('ydb-scenario', { detail: { workload: wl, label: w.label } }));
  }
  document.querySelectorAll('#db-wl button').forEach(function (x) { x.onclick = function () { wl = x.dataset.wl; document.querySelectorAll('#db-wl button').forEach(function (y) { y.classList.toggle('on', y === x); }); draw(); }; });
  document.querySelectorAll('#db-base button').forEach(function (x) { x.onclick = function () { base = x.dataset.base; document.querySelectorAll('#db-base button').forEach(function (y) { y.classList.toggle('on', y === x); }); draw(); }; });
  draw();
}

// ── cost calculator presets, wired to the dashboard scenario ──
function initPresets() {
  if (!$('mp')) return;
  var P = {
    dash: null,
    readheavy: { 'm-docs': 50, 'm-val': 1, 'm-keys': 1, 'm-qps': 50, 'm-hit': 95 },
    writelog: { 'm-docs': 500, 'm-val': 2, 'm-keys': 1, 'm-qps': 5, 'm-hit': 40 },
    ai: { 'm-docs': 250, 'm-val': 50, 'm-keys': 20, 'm-qps': 200, 'm-hit': 85 }
  };
  var scenario = { zipf95: { 'm-docs': 1, 'm-val': 1, 'm-keys': 1, 'm-qps': 6, 'm-hit': 95 }, unif50: { 'm-docs': 1, 'm-val': 1, 'm-keys': 1, 'm-qps': 1, 'm-hit': 50 } };
  var current = 'zipf95';
  document.addEventListener('ydb-scenario', function (e) { current = e.detail.workload; $('mp-label').textContent = e.detail.label; });
  function apply(vals) { Object.keys(vals).forEach(function (id) { var el = $(id); if (el) { el.value = vals[id]; el.dispatchEvent(new Event('input', { bubbles: true })); } }); }
  document.querySelectorAll('#mp button').forEach(function (b) {
    b.onclick = function () {
      document.querySelectorAll('#mp button').forEach(function (x) { x.classList.toggle('on', x === b); });
      apply(b.dataset.p === 'dash' ? scenario[current] : P[b.dataset.p]);
    };
  });
}

// ── hero ticker ──
function initTicker() {
  var el = $('ticker'); if (!el) return;
  var c = MEASURED.crash, items = [
    '1.5 µs median read · 95% reads, zipfian, 10k keys',
    (c ? c.lost + ' acknowledged writes lost · ' + c.cycles + ' kill -9 cycles' : '0 acknowledged writes lost in crash testing'),
    '8,212 / 8,212 single-byte corruptions detected',
    '0 servers to run · 0 third-party dependencies'
  ], i = 0;
  function show() { el.textContent = items[i++ % items.length]; }
  show(); setInterval(show, 4000);
}

function boot() { initLab(); initTabs(); initBloom(); initSparse(); initLeveled(); initCrash(); initIntegrity(); initDash(); initPresets(); initTicker(); }
if (document.readyState === 'loading') addEventListener('DOMContentLoaded', boot); else boot();
})();
