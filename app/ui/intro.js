// First launch: black; the five levels of the storage engine reveal and
// close in; the opened screen (the levels over a traversal graph on the
// left, sign-in on the right); Get Started's surge; the end line; then the
// app, with the in-app walkthrough in the
// bottom panel. The level and graph animation lives in cine.js, shared by
// the intro and Get Started. Seen-or-not lives in the app-data folder
// (`intro_seen`, `intro_set_seen` in src-tauri/src/intro.rs), mirrored in
// localStorage. The full state spec is in app/README.md, "First launch".
//
// Nobody signs in yet: accounts come with youdaheDB Cloud. The Google,
// GitHub and email buttons only show a note saying so. This file never
// reads the email or password fields (it only empties them), never opens a
// provider page, and never sends or stores anything they hold. There is no
// <form>, so nothing can submit. "Get Started" is the way in.
//
// The server starts in the background the whole time; its state shows on
// the opened screen, and if it fails the error and a restart are there
// (and in the app's banner once inside).
(function () {
  'use strict';
  var $ = function (id) { return document.getElementById(id); };
  var KEY = 'youdahedb.intro.seen';
  var reduce = window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches;
  var app = null;     // set by init(): setView, setLogTab, restart, invoke
  var stage = 0;      // 0 off, 1 closed (reveal), 2 opened, 5 Get Started, 4 in-app walkthrough
  var timers = [];
  var step = 0;
  var gate = $('gate'), cv = $('cv'), left = $('g-left'), right = $('g-right');
  var LAYERS = [].slice.call(document.querySelectorAll('#g-layers .ly'));

  function later(ms, f) { timers.push(setTimeout(f, ms)); }
  function clear() { timers.forEach(clearTimeout); timers = []; }
  function appInert(on) {
    var a = document.querySelector('.app');
    if (on) a.setAttribute('inert', ''); else a.removeAttribute('inert');
  }
  function restartAnim(el, cls) { el.classList.remove(cls); void el.offsetWidth; el.classList.add(cls); }

  // a pulse reaching a level lights its marker for a moment
  var lit = [];
  var cine = YCine.create({
    stage: left, canvas: $('g-net'), layers: LAYERS,
    onHit: function (i) {
      var li = LAYERS[i];
      li.classList.add('hit');
      clearTimeout(lit[i]);
      lit[i] = setTimeout(function () { li.classList.remove('hit'); }, 240);
    }
  });

  /* ── timings (ms), as in app/README.md ── */
  var BLACK = 400;          // black before anything
  var CLOSE = 1500;         // the levels have shown; they close in
  var CLOSE_MS = 550;
  var OPEN = 2300;          // the stack opens into the opened screen
  var OPEN_MS = 800;

  /* ── 1: black, the five levels reveal, then close in ── */
  function start() {
    clear();
    endTour(false);
    stage = 1;
    gate.classList.remove('boot', 'gone');
    gate.hidden = false;
    appInert(true);
    $('g-end').hidden = true;
    $('g-end').classList.remove('on');
    cv.hidden = false;
    cv.className = 'cv pre';
    right.classList.remove('rise');
    left.classList.remove('enter');
    msg(false);
    cine.pause();
    cine.measure();
    if (reduce) { cine.pose('open', 0); cine.still(); opened(); return; }
    cine.pose('reveal', 0);
    left.style.visibility = 'hidden';
    later(BLACK, function () { left.style.visibility = ''; restartAnim(left, 'enter'); });
    later(CLOSE, function () { cine.pose('closed', CLOSE_MS); });
    later(OPEN, function () { if (stage === 1) open(false); });
  }
  // the stack opens out: levels to their places, the graph fades in and runs,
  // the sign-in side rises
  function open(now) {
    clear();
    left.style.visibility = '';
    left.classList.remove('enter');
    if (now) cine.pose('open', 0);
    else cine.pose('open', OPEN_MS, 'cubic-bezier(.16,1,.3,1)');
    cine.play();
    cv.classList.remove('pre');
    restartAnim(right, 'rise');
    opened();
  }
  function opened() {
    stage = 2;
    cv.classList.remove('pre');
    $('g-start').focus({ preventScroll: true });
  }
  // a click, Enter or Esc skips the reveal
  gate.addEventListener('click', function () { if (stage === 1) open(true); });

  // the placeholders: Google, GitHub, email. They say accounts aren't here yet
  // and point at the way in. The password field is emptied, never read.
  function msg(on) { $('g-msg').hidden = !on; }
  function placeholder() {
    $('g-pass').value = '';
    msg(true);
    $('g-start').focus({ preventScroll: true });
  }
  [].forEach.call(document.querySelectorAll('#gate [data-placeholder]'), function (b) { b.onclick = placeholder; });
  ['g-mail', 'g-pass'].forEach(function (id) {
    $(id).addEventListener('keydown', function (e) {
      if (e.key === 'Enter') { e.preventDefault(); placeholder(); }
    });
  });

  // the links open in the system browser, by name (open_link in intro.rs)
  [].forEach.call(document.querySelectorAll('#gate [data-link]'), function (b) {
    b.onclick = function () {
      $('g-linkerr').hidden = true;
      if (!app || !app.invoke) { linkErr('Links open from the app, not from a browser tab.'); return; }
      app.invoke('open_link', { name: b.getAttribute('data-link') }).catch(linkErr);
    };
  });
  function linkErr(e) { $('g-linkerr').textContent = String(e); $('g-linkerr').hidden = false; }
  $('g-restart').onclick = function () { if (app) app.restart(); };

  document.addEventListener('keydown', function (e) {
    if (stage === 1 && (e.key === 'Escape' || e.key === 'Enter' || e.key === ' ')) { e.preventDefault(); open(true); return; }
  });
  window.addEventListener('resize', function () {
    if (stage === 1) { open(true); return; }
    if (stage === 2) { cine.measure(); cine.pose('open', 0); if (reduce) cine.still(); }
  });

  /* ── 5: Get Started: the levels centre, a surge runs through all five,
        they close in and zoom through, then the end line ── */
  var CENTER_MS = 700, CLOSE2_MS = 450, ZOOM_MS = 700, END_AT = 500, HOLD = 1500, FADE = 300;
  $('g-start').onclick = function () { if (stage === 2) getStarted(); };
  function getStarted() {
    clear();
    stage = 5;
    $('g-mail').value = '';
    $('g-pass').value = '';
    msg(false);
    markSeen();
    if (reduce) { cv.hidden = true; end(); return; }
    cv.classList.add('out');
    cine.pose('center', CENTER_MS);
    later(CENTER_MS, function () {
      later(cine.surge(), function () {
        cine.pose('closed', CLOSE2_MS);
        later(CLOSE2_MS, function () {
          cine.pose('zoom', ZOOM_MS);
          later(END_AT, end);
        });
      });
    });
  }
  // "Thank you for choosing youdaheDB." / "Build cool sh(i)t", held, then the app
  function end() {
    var e = $('g-end');
    e.hidden = false;
    void e.offsetWidth;
    e.classList.add('on');
    later((reduce ? 0 : 400) + HOLD, enter);
  }
  function enter() {
    clear();
    cine.pause();
    appInert(false);
    stage = 4;
    if (reduce) { gate.hidden = true; cv.hidden = true; tour(); return; }
    gate.classList.add('gone');
    later(FADE, function () { gate.hidden = true; gate.classList.remove('gone'); cv.hidden = true; });
    tour();
  }


  /* ── 4: the in-app walkthrough, a tab in the bottom panel ── */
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
    gate.classList.remove('boot');
    gate.hidden = true;
    appInert(false);
  }

  var PILL = { starting: ['info', 'starting'], running: ['good', 'running'], stopping: ['info', 'stopping'],
    stopped: ['crit', 'stopped'], failed: ['crit', 'stopped'], offline: ['crit', 'not connected'] };

  window.YIntro = {
    // called once by app.js with what the intro needs from the window
    init: function (api) {
      app = api;
      gate.classList.remove('boot');      // the failsafe isn't needed now
      seen().then(function (s) { if (s) skipGate(); else start(); }, skipGate);
    },
    replay: start,
    // true while the first-launch screens cover the app
    open: function () { return stage === 1 || stage === 2 || stage === 5; },
    // the local server's state, on the opened screen:
    // { phase, addr, error }; phase 'offline' when not inside the app
    server: function (s) {
      var p = PILL[s.phase] || ['info', s.phase || 'unknown'];
      var pill = $('g-srv-pill');
      pill.className = 'pill ' + p[0];
      pill.textContent = p[1];
      var bad = p[0] === 'crit';
      var m = bad ? (s.error || 'The local server isn’t running.')
        : s.phase === 'running' ? (s.addr || '') : 'Starting in the background…';
      $('g-srv-msg').textContent = m;
      $('g-srv').classList.toggle('fail', bad);
      $('g-srv').setAttribute('role', bad ? 'alert' : 'status');
      $('g-restart').hidden = !(bad && s.phase !== 'offline');
      $('g-restart').disabled = s.phase === 'starting' || s.phase === 'stopping';
    }
  };
})();
