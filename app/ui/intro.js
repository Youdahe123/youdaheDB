// First launch: a black screen, the intro (the three-slab mark builds with a
// 000-100 counter, then zooms through, ported from the website's intro.js),
// the sign-in screen, then the app with a walkthrough in the bottom panel.
// Seen-or-not lives in the app-data folder (`intro_seen`, `intro_set_seen`
// in src-tauri/src/intro.rs), mirrored in localStorage.
//
// Nobody signs in yet: accounts come with youdaheDB Cloud. The Google,
// GitHub and email buttons only show a note saying so. This file never
// reads the email or password fields (it only empties them), never opens a
// provider page, and never sends or stores anything they hold. "Continue
// without an account" is the way in.
//
// The server starts in the background the whole time; its state shows on
// the sign-in screen, and if it fails the error and a restart are there
// (and in the app's banner once inside).
(function () {
  'use strict';
  var $ = function (id) { return document.getElementById(id); };
  var KEY = 'youdahedb.intro.seen';
  var reduce = window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches;
  var app = null;     // set by init(): setView, setLogTab, restart, invoke
  var stage = 0;      // 0 off, 1 black + intro, 2 sign-in, 4 walkthrough
  var timers = [];
  var step = 0;
  var raf = 0;

  function later(ms, f) { timers.push(setTimeout(f, ms)); }
  function clear() { timers.forEach(clearTimeout); timers = []; cancelAnimationFrame(raf); }
  function appInert(on) {
    var a = document.querySelector('.app');
    if (on) a.setAttribute('inert', ''); else a.removeAttribute('inert');
  }

  /* ── 1: black, then the mark builds and the counter runs (website timing:
        slabs .04/.19/.34 s, counter 900 ms, out at 1180 ms) ── */
  var BLACK = 450, DUR = 900, OUT = 1180, ZOOM = 780;
  function start() {
    clear();
    endTour(false);
    stage = 1;
    var g = $('gate');
    g.classList.remove('boot', 'gone');
    g.hidden = false;
    appInert(true);
    $('si').hidden = true;
    $('si').className = 'si';
    $('gi').hidden = true;
    $('gi').className = 'gi';
    msg(false);
    if (reduce) { later(300, signin); return; }
    later(BLACK, function () {
      var gi = $('gi');
      gi.hidden = false;
      void gi.offsetWidth;            // restart the CSS animations on a replay
      gi.classList.add('on');
      var t0 = performance.now();
      (function tick(now) {
        var p = Math.min(1, (now - t0) / DUR);
        $('gi-n').textContent = String(Math.round((1 - Math.pow(1 - p, 3)) * 100)).padStart(3, '0');
        if (p < 1) raf = requestAnimationFrame(tick);
      })(t0);
      later(OUT, zoom);
    });
  }
  // the mark zooms through and the sign-in screen rises in behind it
  function zoom() {
    if (stage !== 1) return;
    $('gi').classList.add('out');
    signin();
    later(ZOOM, function () { $('gi').hidden = true; });
  }

  /* ── 2: the sign-in screen ── */
  function signin() {
    stage = 2;
    $('gate').classList.add('ready');
    var si = $('si');
    si.hidden = false;
    if (!reduce) { void si.offsetWidth; si.classList.add('rise'); }
    $('si-local').focus({ preventScroll: true });
  }
  // a click or Escape skips the intro, as on the website
  $('gate').addEventListener('click', function () { if (stage === 1) { clear(); $('gi').hidden = true; signin(); } });
  document.addEventListener('keydown', function (e) {
    if (stage === 1 && (e.key === 'Escape' || e.key === 'Enter' || e.key === ' ')) {
      e.preventDefault(); clear(); $('gi').hidden = true; signin();
    }
  });

  // the placeholders: Google, GitHub, email. They say accounts aren't here yet
  // and point at the way in. The password field is emptied, never read.
  function msg(on) { $('si-msg').hidden = !on; }
  function placeholder() {
    $('si-pass').value = '';
    msg(true);
    $('si-local').focus({ preventScroll: true });
  }
  [].forEach.call(document.querySelectorAll('#si [data-placeholder]'), function (b) { b.onclick = placeholder; });
  ['si-email', 'si-pass'].forEach(function (id) {
    $(id).addEventListener('keydown', function (e) {
      if (e.key === 'Enter') { e.preventDefault(); placeholder(); }
    });
  });

  // the way in
  $('si-local').onclick = function () { if (stage === 2) enter(); };
  function enter() {
    clear();
    $('si-email').value = '';
    $('si-pass').value = '';
    msg(false);
    markSeen();
    appInert(false);
    stage = 4;
    var g = $('gate');
    if (reduce) { g.hidden = true; tour(); return; }
    g.classList.add('gone');
    later(240, function () { g.hidden = true; g.classList.remove('gone', 'ready'); });
    tour();
  }

  // the links open in the system browser, by name (open_link in main.rs)
  [].forEach.call(document.querySelectorAll('#si [data-link]'), function (b) {
    b.onclick = function () {
      $('si-linkerr').hidden = true;
      if (!app || !app.invoke) { linkErr('Links open from the app, not from a browser tab.'); return; }
      app.invoke('open_link', { name: b.getAttribute('data-link') }).catch(linkErr);
    };
  });
  function linkErr(e) { $('si-linkerr').textContent = String(e); $('si-linkerr').hidden = false; }

  $('si-restart').onclick = function () { if (app) app.restart(); };

  /* ── 4: the walkthrough, a tab in the bottom panel ── */
  var STEPS = [
    { h: 'What youdaheDB is', view: 'projects', at: null,
      p: 'youdaheDB is a database you run yourself: JSON documents in collections, plus key-value reads, on an LSM storage engine that writes every change to disk before it answers. This app is its console: it runs the server and lets you browse, edit and query what it stores.' },
    { h: 'Projects', view: 'projects', at: '#tree-projects', tag: 'projects',
      p: 'A project is one server. **Local** is the server bundled with this app: it starts when the app opens and stops when you quit. To work with another youdaheDB server, add it by address on the Projects screen (`⌘1`).' },
    { h: 'Collections and documents', view: 'data', at: '#d-wrap', tag: 'documents',
      p: 'The Data screen (`⌘2`) lists your collections in the explorer. Pick one to page through its documents here; select a row to see the whole document on the right. `↑` `↓` move, `←` `→` change page.' },
    { h: 'Insert and edit', view: 'data', at: '#d-new', tag: 'new document',
      p: '**New document** (`N`) inserts one; a collection is created by inserting its first document. To change a document, select it and press `Enter` to edit it, or use **Patch** to change a few fields. `⌘S` saves.' },
    { h: 'Indexes and find', view: 'data', at: ['#ix-form', '#v-data .split-r'], tag: 'indexes',
      p: 'To find documents by a field, add an index on its path here, for example `address.city`. Once it shows ready, **Find by index** (`/`) searches by that field: equal to a value, or within a range.' },
    { h: 'Query', view: 'query', at: '#v-query .qed', tag: 'query',
      p: 'The Query screen (`⌘3`) runs read commands, one per line, like `find users age >= 30` or `doc get users 42`. `⌘↵` runs the line at the cursor; results show as a table or as JSON.' },
    { h: 'Status', view: 'status', at: '#v-status .charts', tag: 'status',
      p: 'The Status screen (`⌘4`) shows the local server: its state, version, port, uptime, data folder and size on disk, ping, and recent warnings and errors. Its logs stream in this panel too.' },
    { h: 'Go anywhere with ⌘K', view: null, at: '#search', tag: '⌘K',
      p: '`⌘K` jumps to a collection, a screen or a project. Type **Replay intro** there to see this again.' },
    { h: 'Coming soon', view: null, at: '#tree-soon', tag: 'coming soon',
      p: '**Graph** (nodes, edges and traversals) and the **Agent** (questions about your server, in plain words) are on the way. They’ll show up here and in the activity bar when they ship.' }
  ];
  // **bold** and `code` in a step's text, built as DOM (no innerHTML)
  function rich(el, s) {
    el.textContent = '';
    s.split(/(\*\*[^*]+\*\*|`[^`]+`)/).forEach(function (part) {
      if (!part) return;
      var n;
      if (part.slice(0, 2) === '**') { n = document.createElement('b'); n.textContent = part.slice(2, -2); }
      else if (part[0] === '`') { n = document.createElement('code'); n.textContent = part.slice(1, -1); }
      else n = document.createTextNode(part);
      el.append(n);
    });
  }
  function tour() {
    step = 0;
    $('pt-tour-wrap').hidden = false;
    if (app) app.setLogTab('tour');
    drawStep();
    $('tour-next').focus({ preventScroll: true });
  }
  function drawStep() {
    var s = STEPS[step];
    if (s.view && app) app.setView(s.view);
    $('tour-h').textContent = s.h;
    $('tour-n').textContent = (step + 1) + ' / ' + STEPS.length;
    rich($('tour-p'), s.p);
    var dots = $('tour-dots');
    dots.textContent = '';
    STEPS.forEach(function (_, i) {
      var d = document.createElement('i');
      if (i < step) d.className = 'done';
      if (i === step) d.className = 'on';
      dots.append(d);
    });
    $('tour-back').disabled = step === 0;
    $('tour-next').textContent = step === STEPS.length - 1 ? 'Finish' : 'Next';
    spot();
  }
  $('tour-next').onclick = function () {
    if (step < STEPS.length - 1) { step++; drawStep(); } else endTour(true);
  };
  $('tour-back').onclick = function () { if (step > 0) { step--; drawStep(); } };
  $('pt-tour').onclick = function () { if (app) app.setLogTab('tour'); spot(); };
  $('pt-tour-x').onclick = function () { endTour(true); };

  function endTour(done) {
    var was = stage === 4;
    $('spot').hidden = true;
    $('pt-tour-wrap').hidden = true;
    if (app && !$('tour').hidden) app.setLogTab('logs');
    stage = 0;
    if (!done) return;
    markSeen();
    if (was && app) app.setView('data');
  }

  /* ── the spotlight follows its element (it moves as data loads) ── */
  function spot() {
    var s = stage === 4 && !$('tour').hidden ? STEPS[step] : null;
    // the first of the step's elements that is on screen now
    var r = null;
    [].concat(s && s.at || []).some(function (q) {
      var el = document.querySelector(q);
      var b = el && el.getBoundingClientRect();
      if (b && b.width && b.height) r = b;
      return !!r;
    });
    var box = $('spot');
    if (!r) { box.hidden = true; return; }
    box.hidden = false;
    box.style.left = Math.round(r.left) + 'px';
    box.style.top = Math.round(r.top) + 'px';
    box.style.width = Math.round(r.width) + 'px';
    box.style.height = Math.round(r.height) + 'px';
    box.classList.toggle('low', r.top < 18);
    $('spot-l').textContent = s.tag;
  }
  setInterval(function () { if (stage === 4) spot(); }, 300);
  window.addEventListener('resize', spot);

  /* ── seen or not ── */
  function markSeen() {
    try { localStorage.setItem(KEY, '1'); } catch (e) { /* private mode */ }
    if (app && app.invoke) app.invoke('intro_set_seen', { seen: true }).catch(function () { /* the localStorage copy stands */ });
  }
  function seen() {
    var local = false;
    try { local = localStorage.getItem(KEY) === '1'; } catch (e) { /* none */ }
    if (!app || !app.invoke) return Promise.resolve(local);
    // the app-data marker is the truth; localStorage only if it can't be read
    return app.invoke('intro_seen').catch(function () { return local; });
  }
  function skipGate() {
    var g = $('gate');
    g.classList.remove('boot');
    g.hidden = true;
    appInert(false);
  }

  var PILL = { starting: ['info', 'starting'], running: ['good', 'running'], stopping: ['info', 'stopping'],
    stopped: ['crit', 'stopped'], failed: ['crit', 'stopped'], offline: ['crit', 'not connected'] };

  window.YIntro = {
    // called once by app.js with what the intro needs from the window
    init: function (api) {
      app = api;
      $('gate').classList.remove('boot');      // the failsafe isn't needed now
      seen().then(function (s) { if (s) skipGate(); else start(); }, skipGate);
    },
    replay: start,
    // true while the black screen, intro or sign-in screen covers the app
    open: function () { return stage === 1 || stage === 2; },
    // the local server's state, shown on the sign-in screen:
    // { phase, addr, error }; phase 'offline' when not inside the app
    server: function (s) {
      var p = PILL[s.phase] || ['info', s.phase || 'unknown'];
      var pill = $('si-srv-pill');
      pill.className = 'pill ' + p[0];
      pill.textContent = p[1];
      var bad = p[0] === 'crit';
      var m = bad ? (s.error || 'The local server isn’t running.')
        : s.phase === 'running' ? (s.addr || '') : 'Starting in the background…';
      $('si-srv-msg').textContent = m;
      $('si-srv').classList.toggle('fail', bad);
      $('si-srv').setAttribute('role', bad ? 'alert' : 'status');
      $('si-restart').hidden = !(bad && s.phase !== 'offline');
      $('si-restart').disabled = s.phase === 'starting' || s.phase === 'stopping';
    }
  };
})();
