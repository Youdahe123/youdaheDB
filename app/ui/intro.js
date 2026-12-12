// First launch: the intro (LSM layers resolve into "Welcome to youdaheDB."),
// the "Continue with Google" step, the home line, then a walkthrough in the
// bottom panel. Seen-or-not lives in the app-data folder (`intro_seen`,
// `intro_set_seen` in src-tauri/src/intro.rs), mirrored in localStorage.
//
// "Continue with Google" signs nobody in: Google sign-in comes with
// youdaheDB Cloud. The button only moves the flow on.
//
// The intro covers the views only and never waits on the server: it starts
// in the background, its logs keep streaming below, and if it fails the
// error shows over the intro (down()).
(function () {
  'use strict';
  var $ = function (id) { return document.getElementById(id); };
  var KEY = 'youdahedb.intro.seen';
  var reduce = window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches;
  var app = null;     // set by init(): setView, setLogTab, restart, invoke
  var stage = 0;      // 0 off, 1 layers, 2 google, 3 home line, 4 walkthrough
  var timers = [];
  var shownAt = 0;    // when the home line started to show
  var step = 0;

  function later(ms, f) { timers.push(setTimeout(f, ms)); }
  function clear() { timers.forEach(clearTimeout); timers = []; }
  function cls(c) { $('intro').className = 'intro' + (c ? ' ' + c : ''); }

  /* ── 1: layers assemble, compact, resolve into the wordmark ── */
  function start() {
    clear();
    endTour(false);
    var el = $('intro');
    el.hidden = false;
    $('intro-layers').hidden = false;
    $('intro-say1').hidden = true;
    $('intro-gsi').hidden = true;
    $('intro-bars').hidden = true;
    $('intro-say3').hidden = true;
    stage = 1;
    if (reduce) { wordmark(); later(900, google); return; }
    cls('a1');
    // restart the CSS animations on a replay
    void el.offsetWidth;
    later(820, function () { cls('a1 a2'); });
    later(1150, wordmark);
    later(1950, google);
  }
  function wordmark() {
    cls('a1 a2 a3' + (reduce ? ' now' : ''));
    $('intro-say1').hidden = false;
  }
  /* ── 2: Continue with Google (bypassed until youdaheDB Cloud) ── */
  function google() {
    clear();
    wordmark();
    stage = 2;
    $('intro-gsi').hidden = false;
    $('intro-google').focus({ preventScroll: true });
  }
  /* ── 3: the home line ── */
  function home() {
    clear();
    stage = 3;
    cls(reduce ? 'now' : '');
    $('intro-layers').hidden = true;
    $('intro-say1').hidden = true;
    $('intro-gsi').hidden = true;
    $('intro-bars').hidden = false;
    $('intro-say3').hidden = false;
    $('intro').focus({ preventScroll: true });
    shownAt = Date.now();
    later(reduce ? 1600 : 2000, leave);
  }
  function leave() {
    clear();
    stage = 4;
    if (reduce) { $('intro').hidden = true; tour(); return; }
    cls('now out');
    later(200, function () { $('intro').hidden = true; cls(''); });
    tour();
  }
  // a click or Enter shows the end of a stage at once; the text always shows
  function skip() {
    if (stage === 1) google();
    else if (stage === 3) {
      if (Date.now() - shownAt < 700 && !$('intro').classList.contains('now')) cls('now');
      else leave();
    }
  }
  $('intro').tabIndex = -1;
  $('intro').addEventListener('click', function (e) {
    if (e.target.closest('button')) return;
    skip();
  });
  document.addEventListener('keydown', function (e) {
    if (stage !== 1 && stage !== 3) return;
    if (e.key !== 'Enter' && e.key !== ' ' && e.key !== 'Escape') return;
    var t = e.target;
    if (t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'BUTTON')) return;
    e.preventDefault();
    skip();
  });
  $('intro-google').onclick = function () { if (stage === 2) home(); };
  $('intro-restart').onclick = function () { if (app) app.restart(); };

  /* ── 4: walkthrough, a tab in the bottom panel ── */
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

  window.YIntro = {
    // called once by app.js with what the intro needs from the window
    init: function (api) {
      app = api;
      seen().then(function (s) { if (!s) start(); });
    },
    replay: start,
    // the server's trouble, shown over the intro while it plays (null: none)
    down: function (msg, canRestart) {
      $('intro-err').hidden = !msg;
      $('intro-err-msg').textContent = msg || '';
      $('intro-restart').hidden = !canRestart;
    }
  };
})();
