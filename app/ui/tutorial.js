// The Tutorial screen: a scripted walkthrough "video" of connecting a real
// project to youdaheDB (an editor, a terminal and this app, step by step,
// with captions), the code to copy with this computer's port and the app's
// version filled in, and a live check that reads tutorial / hello from the
// local server every 1.5 s while the screen is open.
//
// No media: the CSP allows nothing from outside, so the player draws each
// frame from the script below. A frame is a pure function of the chapter and
// the time, so scrubbing, stepping and reduced motion all draw the same way.
// The data and pure functions are on window.YTut for the tests
// (app/scripts/tutorial.test.cjs); mount() wires the DOM.
(function () {
  'use strict';

  var VERSION_FALLBACK = '0.1.3';   // tauri.conf.json; used if app.getVersion isn't allowed
  var DL = 'https://github.com/Youdahe123/youdaheDB/releases/download/v{VERSION}/';

  var HELLO_PY = 'from youdahedb import Client\n\n' +
    'db = Client.desktop({PORT})\n' +
    'db.upsert("tutorial", "hello", {"from": "python", "ok": True})\n' +
    'print(db.get_doc("tutorial", "hello"))\n';
  var HELLO_TS = 'import { Client } from "youdahedb";\n\n' +
    'const db = Client.desktop({PORT});\n' +
    'await db.upsert("tutorial", "hello", { from: "typescript", ok: true });\n' +
    'console.log(await db.getDoc("tutorial", "hello"));\n' +
    'db.close();\n';
  var CONNECT_PY = 'from youdahedb import Client\n\ndb = Client.desktop({PORT})\n';
  var SIGNUP_BEFORE = 'def save_signup(email, name):\n    # TODO: store the signup\n    pass\n\n' +
    'save_signup("ada@example.com", "Ada")\n';
  var SIGNUP_AFTER = 'from youdahedb import Client\n\n' +
    'db = Client.desktop({PORT})\n\n' +
    'def save_signup(email, name):\n' +
    '    db.upsert("signups", email, {"email": email, "name": name})\n\n' +
    'save_signup("ada@example.com", "Ada")\n' +
    'print(db.get_doc("signups", "ada@example.com"))\n';
  var PIP = 'pip install ' + DL + 'youdahedb-{VERSION}-py3-none-any.whl';
  var NPM = 'npm install ' + DL + 'youdahedb-{VERSION}.tgz';
  var PROMPT = 'Use the youdaheDB Python SDK (from youdahedb import Client) to save each signup to a ' +
    '\'signups\' collection. Connect with Client.desktop({PORT}).';
  var MCP_ADD = 'claude mcp add youdahedb -- youdahedb-mcp --addr 127.0.0.1:{PORT}';
  var MCP_ASK = 'what collections are in my youdaheDB?';

  // A step: `cap` is the caption; `pane` the pane it's about. It may change
  // the editor (`file`), type a terminal command (`cmd`, then `out`), type a
  // prompt in the editor's Claude Code panel (`prompt`, then `reply`), or
  // set the app pane (`app`). Typing a file that extends the one shown types
  // only the new part.
  var CHAPTERS = [
    { id: 'fit', title: 'How it fits together', steps: [
      { pane: 'app', app: { view: 'status' },
        cap: 'This app runs a youdaheDB server on this computer. It starts with the app and stops when you quit.' },
      { pane: 'app', app: { view: 'status', mark: 'port' },
        cap: 'Status shows the server’s local port: {PORT}. Your code needs that number.' },
      { pane: 'ide', file: { name: 'connect.py', lang: 'py', code: CONNECT_PY },
        cap: 'Your code connects with an SDK. Client.desktop({PORT}) signs in with the app’s desktop login and uses loopback only, so nothing leaves this computer.' },
      { pane: 'ide', file: { name: 'connect.py', lang: 'py', code: CONNECT_PY + '\n# switched projects or restarted the app? connect again\ndb = Client.desktop({PORT})\n' },
        cap: 'Reconnect after you switch projects or restart the app: make a new client.' },
      { pane: 'app', app: { view: 'status', mark: 'port' },
        cap: 'Next, pick Python or TypeScript on the left. The code under the player has your port filled in.' }
    ], blocks: [
      { label: 'connect.py', lang: 'py', text: CONNECT_PY }
    ] },

    { id: 'python', title: 'Python', steps: [
      { pane: 'term', cmd: PIP, out: ['Successfully installed youdahedb-{VERSION}'],
        cap: 'Install the Python SDK. It needs Python 3.9 or newer and has no dependencies.' },
      { pane: 'ide', file: { name: 'hello.py', lang: 'py', code: HELLO_PY },
        cap: 'Make hello.py. Client.desktop({PORT}) connects to this app’s server. upsert writes the document hello to the collection tutorial, and creates the collection if needed.' },
      { pane: 'term', cmd: 'python3 hello.py', out: ['{\'from\': \'python\', \'ok\': True}'],
        cap: 'Run it. get_doc reads the document back, and the script prints it.' },
      { pane: 'app', app: { view: 'data', coll: 'tutorial', rows: [['hello', [['from', '"python"'], ['ok', 'true']]]] },
        cap: 'In the app, Data now lists the collection tutorial with the document hello.' },
      { pane: 'app', app: { view: 'data', coll: 'tutorial', rows: [['hello', [['from', '"python"'], ['ok', 'true']]]], light: 'python' },
        cap: 'The check under the player turns green when your own code does this. Copy the code below and run it.' }
    ], blocks: [
      { label: 'Install', lang: 'sh', text: PIP },
      { label: 'hello.py', lang: 'py', text: HELLO_PY },
      { label: 'Run', lang: 'sh', text: 'python3 hello.py' }
    ] },

    { id: 'node', title: 'TypeScript / Node', steps: [
      { pane: 'term', cmd: NPM, out: ['added 1 package in 1s'],
        cap: 'Install the SDK. It needs Node 18 or newer, includes TypeScript types and has no dependencies.' },
      { pane: 'ide', file: { name: 'hello.ts', lang: 'ts', code: HELLO_TS },
        cap: 'Make hello.ts. Each call returns a promise, so await it. close() ends the connection so the script can exit.' },
      { pane: 'term', cmd: 'npx tsx hello.ts', out: ['{ from: \'typescript\', ok: true }'],
        cap: 'Run it with npx tsx hello.ts. getDoc reads the document back, and the script prints it.' },
      { pane: 'app', app: { view: 'data', coll: 'tutorial', rows: [['hello', [['from', '"typescript"'], ['ok', 'true']]]] },
        cap: 'In the app, Data now lists the collection tutorial with the document hello.' },
      { pane: 'app', app: { view: 'data', coll: 'tutorial', rows: [['hello', [['from', '"typescript"'], ['ok', 'true']]]], light: 'typescript' },
        cap: 'The check under the player turns green when your own code does this. Copy the code below and run it.' }
    ], blocks: [
      { label: 'Install', lang: 'sh', text: NPM },
      { label: 'hello.ts', lang: 'ts', text: HELLO_TS },
      { label: 'Run', lang: 'sh', text: 'npx tsx hello.ts' }
    ] },

    { id: 'claude', title: 'Let Claude Code write it', steps: [
      { pane: 'ide', file: { name: 'signup.py', lang: 'py', code: SIGNUP_BEFORE, instant: true },
        cap: 'Start from your own project. Here, signup.py has a signup handler that doesn’t store anything yet.' },
      { pane: 'claude', prompt: PROMPT,
        cap: 'In your editor’s Claude Code panel, ask for the SDK by name, with Client.desktop({PORT}) so it connects to this app’s server.' },
      { pane: 'claude', reply: ['Reading signup.py', 'Editing signup.py: connect with Client.desktop({PORT}) and upsert each signup'],
        file: { name: 'signup.py', lang: 'py', code: SIGNUP_AFTER, fast: true },
        cap: 'Claude edits the file. Read the change before you keep it.' },
      { pane: 'term', cmd: 'python3 signup.py', out: ['{\'email\': \'ada@example.com\', \'name\': \'Ada\'}'],
        cap: 'Run it.' },
      { pane: 'app', app: { view: 'data', coll: 'signups', rows: [['ada@example.com', [['email', '"ada@example.com"'], ['name', '"Ada"']]]] },
        cap: 'The signup appears in Data, in the new collection signups.' }
    ], blocks: [
      { label: 'Prompt for Claude Code', lang: 'text', text: PROMPT }
    ] },

    { id: 'mcp', title: 'Claude via MCP', badge: 'Next release', steps: [
      { pane: 'term',
        cap: 'Next release: the youdaheDB MCP server isn’t in this version yet. This chapter shows how it will work.' },
      { pane: 'term', cmd: MCP_ADD, out: ['Added stdio MCP server youdahedb'],
        cap: 'Add it to Claude Code with one command, pointed at this app’s server on port {PORT}.' },
      { pane: 'claude', prompt: MCP_ASK, reply: ['› list_collections', 'Your youdaheDB has 2 collections: signups and tutorial.'],
        cap: 'Ask in plain words. Claude calls the list_collections tool and answers from your database.' },
      { pane: 'claude',
        cap: 'It starts read-only. To let Claude write, add --allow-writes to the command.' }
    ], blocks: [
      { label: 'Add to Claude Code', lang: 'sh', text: MCP_ADD, note: 'Next release' },
      { label: 'Ask Claude', lang: 'text', text: MCP_ASK, note: 'Next release' }
    ] }
  ];

  /* ── live values ── */
  function fill(s, v) {
    v = v || {};
    return String(s).replace(/\{PORT\}/g, v.port || 'PORT').replace(/\{VERSION\}/g, v.version || VERSION_FALLBACK);
  }
  // the port of an address like 127.0.0.1:54321, or null
  function portOf(addr) {
    var m = addr && /:(\d+)$/.exec(addr);
    return m ? m[1] : null;
  }

  /* ── syntax colours: the .code classes (k keyword, l label, s string,
        n number, p property, c comment) ── */
  var KW = {
    py: ' from import def return if else for in with as async await pass None True False ',
    ts: ' import from const let await async function return new true false null ',
    sh: ''
  };
  function tokens(text, lang) {
    var out = [], m, line = true;
    var cm = lang === 'ts' ? '\\/\\/[^\\n]*' : lang === 'text' ? '(?!)' : '#[^\\n]*';
    var re = new RegExp('(' + cm + ')|("(?:[^"\\\\\\n]|\\\\.)*"|\'(?:[^\'\\\\\\n]|\\\\.)*\')|' +
      '(\\b\\d+(?:\\.\\d+)*\\b)|(--?[A-Za-z][\\w-]*)|([A-Za-z_$][\\w$]*)|([\\s\\S])', 'g');
    while ((m = re.exec(text))) {
      var t = m[0], c = null;
      if (lang === 'text') c = null;
      else if (m[1]) c = 'c';
      else if (m[2]) c = 's';
      else if (m[3]) c = 'n';
      else if (m[4]) c = lang === 'sh' ? 'p' : null;
      else if (m[5]) {
        var prev = out.length ? out[out.length - 1].t : '';
        if (lang === 'sh') c = line ? 'k' : null;
        else if (KW[lang].indexOf(' ' + t + ' ') >= 0) c = 'k';
        else if (/\.$/.test(prev)) c = 'p';
        else if (/^[A-Z]/.test(t)) c = 'l';
      }
      if (t === '\n') line = true;
      else if (!/^\s$/.test(t)) line = false;
      var last = out[out.length - 1];
      if (last && last.c === c && c == null) last.t += t;
      else out.push({ t: t, c: c });
    }
    return out;
  }

  /* ── the timeline ── */
  var CHAR = 24, CHAR_FAST = 9, CHAR_CMD = 30, CHAR_PROMPT = 22, LINE = 320, TAIL = 900, READ = 62, MIN = 2600;
  function typedText(s, v) {
    return s.file && !s.file.instant ? fill(s.file.code, v) : s.cmd ? fill(s.cmd, v) : s.prompt ? fill(s.prompt, v) : '';
  }
  // each step with its start, end and typing span in ms (at 1x)
  function plan(ch, v) {
    var at = 0, prevFile = null;
    return ch.steps.map(function (s) {
      var text = '', from = 0, rate = CHAR;
      if (s.file) {
        var code = fill(s.file.code, v);
        if (!s.file.instant) {
          text = code;
          // typing extends the file shown: only the new part types
          if (prevFile && prevFile.name === s.file.name && code.indexOf(prevFile.text) === 0) from = prevFile.text.length;
          rate = s.file.fast ? CHAR_FAST : CHAR;
        }
        prevFile = { name: s.file.name, text: code };
      } else if (s.cmd) { text = fill(s.cmd, v); rate = CHAR_CMD; }
      else if (s.prompt) { text = fill(s.prompt, v); rate = CHAR_PROMPT; }
      var lines = (s.out || []).length + (s.reply || []).length;
      var typeMs = (text.length - from) * rate;
      var outMs = lines ? lines * LINE + 200 : 0;
      var cap = fill(s.cap, v);
      var dur = Math.max(MIN, typeMs + outMs + TAIL, cap.length * READ);
      var p = { step: s, start: at, end: at + dur, typeMs: typeMs, from: from, rate: rate, text: text, cap: cap };
      at += dur;
      return p;
    });
  }
  function total(pl) { return pl.length ? pl[pl.length - 1].end : 0; }
  function stepAt(pl, t) {
    for (var i = 0; i < pl.length; i++) if (t < pl[i].end) return i;
    return pl.length - 1;
  }
  // What the stage shows at time t. With `still`, the current step shows its
  // final frame (reduced motion).
  function frame(pl, t, v, still) {
    var i = stepAt(pl, t);
    var f = { step: i, pane: pl[i].step.pane, cap: pl[i].cap, ide: null, term: [], claude: null, app: { view: 'status' } };
    for (var j = 0; j <= i; j++) {
      var p = pl[j], s = p.step, lt = j < i || still ? Infinity : t - p.start;
      var typed = Math.min(p.text.length, p.from + Math.max(0, Math.floor(lt / p.rate)));
      var done = typed >= p.text.length;
      var shownLines = done ? Math.max(0, Math.floor((lt - p.typeMs) / LINE) + 1) : 0;
      if (s.file) {
        var code = fill(s.file.code, v);
        // a reply comes first, then the edit
        var wait = s.reply ? s.reply.length * LINE + 200 : 0;
        var n = s.file.instant ? code.length : (j < i || still ? code.length : Math.min(code.length, p.from + Math.max(0, Math.floor((lt - wait) / p.rate))));
        if (s.reply && lt < wait && f.ide) n = -1;      // the old file stays until the reply
        if (n >= 0) f.ide = { name: s.file.name, lang: s.file.lang, text: code, n: n, typing: n < code.length };
      }
      if (s.cmd) f.term.push({ cmd: fill(s.cmd, v), n: typed, typing: !done, out: (s.out || []).slice(0, shownLines).map(function (o) { return fill(o, v); }) });
      if (s.prompt) f.claude = { prompt: fill(s.prompt, v), n: typed, typing: !done, reply: [] };
      if (s.reply) {
        if (!f.claude) f.claude = { prompt: '', n: 0, typing: false, reply: [] };
        var k = s.prompt ? shownLines : (j < i || still ? s.reply.length : Math.max(0, Math.floor(lt / LINE) + 1));
        f.claude.reply = f.claude.reply.concat(s.reply.slice(0, k).map(function (r) { return fill(r, v); }));
      }
      if (s.pane === 'claude' && !f.claude) f.claude = { prompt: '', n: 0, typing: false, reply: [] };
      if (s.app) f.app = s.app;
    }
    return f;
  }

  /* ── the live check: what a db_get answer (or error) means ── */
  function classify(r, e) {
    if (e) {
      var code = e && typeof e === 'object' ? e.code : null;
      var msg = e && typeof e === 'object' && 'message' in e ? e.message : String(e);
      // the collection doesn't exist yet: nothing has been written, keep waiting
      if (code === 'NOT_FOUND' || /no such collection|collection .*(not found|does ?n[o’']t exist)/i.test(msg)) return { state: 'wait' };
      if (code === 'OFFLINE' || code === 'NETWORK' || code === 'SHUTTING_DOWN') return { state: 'down', msg: msg };
      return { state: 'error', msg: (code ? code + ': ' : '') + msg };
    }
    if (!r || r.value == null) return { state: 'wait' };
    var doc = null;
    try { doc = JSON.parse(r.value); } catch (x) { doc = null; }
    return { state: 'ok', raw: r.value, from: doc && typeof doc.from === 'string' ? doc.from : null };
  }
  function sdkName(from) {
    if (from === 'python') return 'the Python SDK';
    if (from === 'typescript') return 'the TypeScript SDK';
    return from ? 'from: "' + from + '"' : 'no from field';
  }

  var T = {
    CHAPTERS: CHAPTERS, VERSION_FALLBACK: VERSION_FALLBACK,
    fill: fill, portOf: portOf, tokens: tokens, plan: plan, total: total, stepAt: stepAt, frame: frame,
    classify: classify, sdkName: sdkName, mount: mount
  };
  window.YTut = T;

  /* ════════ the screen (runs in the window only) ════════ */
  function mount(api) {
    var $ = function (id) { return document.getElementById(id); };
    var reduce = window.matchMedia && matchMedia('(prefers-reduced-motion: reduce)').matches;
    var tauriApp = window.__TAURI__ && window.__TAURI__.app;
    var vars = { port: null, version: null };
    var P = { ch: 0, t: 0, playing: false, speed: 1, last: 0, raf: 0, plan: null, key: '' };
    var shown = false, pollTimer = 0, lastCheck = null;

    function h(tag, cls, text) {
      var el = document.createElement(tag);
      if (cls) el.className = cls;
      if (text != null) el.textContent = text;
      return el;
    }

    if (tauriApp && tauriApp.getVersion) {
      tauriApp.getVersion().then(function (ver) { vars.version = ver; replan(); drawBlocks(); }).catch(function () { /* the fallback stands */ });
    }

    /* chapters */
    function drawChapters() {
      var box = $('tu-chapters');
      box.textContent = '';
      CHAPTERS.forEach(function (c, i) {
        var b = h('button', 'it' + (c.badge ? ' badge' : '') + (i === P.ch ? ' sel' : ''));
        b.type = 'button';
        if (i === P.ch) b.setAttribute('aria-current', 'true');
        b.append(h('span', 'g', String(i + 1)), h('span', 'nm', c.title));
        if (c.badge) { var pl = h('span', 'pill info r', c.badge.toLowerCase()); b.append(pl); }
        else b.append(h('span', 'r', clock(total(plan(c, vars)))));
        b.onclick = function () { openChapter(i, !reduce); };
        box.append(b);
      });
    }
    function openChapter(i, play) {
      P.ch = i; P.t = 0; P.key = '';
      replan();
      drawChapters();
      drawBlocks();
      var c = CHAPTERS[i];
      $('tu-crumb').textContent = c.title;
      $('tu-h').textContent = 'Chapter ' + (i + 1) + ' · ' + c.title;
      $('tu-h-n').textContent = c.badge ? c.badge : c.steps.length + ' steps';
      if (play) setPlaying(true); else { setPlaying(false); draw(); }
    }
    function replan() {
      P.plan = plan(CHAPTERS[P.ch], vars);
      P.t = Math.min(P.t, total(P.plan));
      P.key = '';
      drawTicks();
      draw();
    }

    /* the clock */
    function clock(ms) {
      var s = Math.round(ms / 1000);
      return Math.floor(s / 60) + ':' + String(s % 60).padStart(2, '0');
    }
    function setPlaying(on) {
      if (on && P.t >= total(P.plan)) P.t = 0;
      P.playing = on && shown;
      $('tu-play').textContent = P.playing ? '❚❚ Pause' : '▶ Play';
      $('tu-play').setAttribute('aria-label', P.playing ? 'Pause' : 'Play');
      cancelAnimationFrame(P.raf);
      if (P.playing) { P.last = performance.now(); P.raf = requestAnimationFrame(tick); }
      draw();
    }
    function tick(now) {
      if (!P.playing) return;
      P.t += (now - P.last) * P.speed;
      P.last = now;
      if (P.t >= total(P.plan)) { P.t = total(P.plan); setPlaying(false); return; }
      draw();
      P.raf = requestAnimationFrame(tick);
    }
    function seek(t) { P.t = Math.max(0, Math.min(total(P.plan), t)); draw(); }
    function nextStep() {
      var i = stepAt(P.plan, P.t);
      if (i < P.plan.length - 1) seek(P.plan[i + 1].start);
      else if (P.t < total(P.plan)) { seek(total(P.plan)); if (P.playing) setPlaying(false); }
      else if (P.ch < CHAPTERS.length - 1) openChapter(P.ch + 1, P.playing);
    }
    function prevStep() {
      var i = stepAt(P.plan, P.t);
      if (P.t >= total(P.plan)) i = P.plan.length - 1;
      if (P.t - P.plan[i].start > 1200 / P.speed && !reduce) seek(P.plan[i].start);
      else if (i > 0) seek(P.plan[i - 1].start);
      else if (P.ch > 0) { openChapter(P.ch - 1, false); seek(P.plan[P.plan.length - 1].start); }
      else seek(0);
    }

    /* the scrubber */
    function drawTicks() {
      var box = $('tu-ticks');
      box.textContent = '';
      var all = total(P.plan);
      P.plan.forEach(function (p, i) {
        if (!i) return;
        var t = h('i');
        t.style.left = (p.start / all * 100) + '%';
        box.append(t);
      });
    }
    var bar = $('tu-bar');
    function fromPointer(e) {
      var r = bar.getBoundingClientRect();
      return Math.max(0, Math.min(1, (e.clientX - r.left) / r.width)) * total(P.plan);
    }
    var dragging = false;
    bar.addEventListener('pointerdown', function (e) { dragging = true; bar.setPointerCapture(e.pointerId); seek(fromPointer(e)); });
    bar.addEventListener('pointermove', function (e) { if (dragging) seek(fromPointer(e)); });
    bar.addEventListener('pointerup', function () { dragging = false; });
    bar.addEventListener('keydown', function (e) {
      if (e.key === 'Home') { e.preventDefault(); seek(0); }
      else if (e.key === 'End') { e.preventDefault(); seek(total(P.plan)); }
    });

    /* controls */
    $('tu-play').onclick = function () { setPlaying(!P.playing); };
    $('tu-next').onclick = nextStep;
    $('tu-prev').onclick = prevStep;
    $('tu-restart').onclick = function () { P.t = 0; setPlaying(!reduce); };
    [].forEach.call(document.querySelectorAll('#tu-speed .chip'), function (b) {
      b.onclick = function () {
        P.speed = Number(b.dataset.speed);
        [].forEach.call(document.querySelectorAll('#tu-speed .chip'), function (o) {
          o.classList.toggle('on', o === b);
          o.setAttribute('aria-pressed', o === b);
        });
      };
    });
    document.addEventListener('keydown', function (e) {
      if (!shown || (api.blocked && api.blocked())) return;
      var t = e.target, tag = t && t.tagName;
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || (t && t.isContentEditable)) return;
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      if (!t || !t.closest) t = document.body;
      var inPlayer = t.closest('#tu-player');
      // Space is play/pause in the player and on the page; on other buttons it presses them
      if (e.key === ' ' && (inPlayer || tag === 'BODY' || !t.closest('button'))) { e.preventDefault(); setPlaying(!P.playing); }
      else if (e.key === 'ArrowRight' && (inPlayer || tag === 'BODY')) { e.preventDefault(); nextStep(); }
      else if (e.key === 'ArrowLeft' && (inPlayer || tag === 'BODY')) { e.preventDefault(); prevStep(); }
    });

    /* ── drawing a frame ── */
    function paintTokens(box, toks, n, caret) {
      // the first n characters, as numbered lines
      var lines = [[]], left = n;
      toks.some(function (tk) {
        if (left <= 0) return true;
        var t = tk.t.slice(0, left);
        left -= t.length;
        t.split('\n').forEach(function (part, k) {
          if (k) lines.push([]);
          if (part) lines[lines.length - 1].push({ t: part, c: tk.c });
        });
        return false;
      });
      if (!caret && lines.length > 1 && !lines[lines.length - 1].length) lines.pop();
      box.textContent = '';
      lines.forEach(function (segs, i) {
        var row = h('div', 'ln');
        var tx = h('span', 'tx');
        segs.forEach(function (s) { tx.append(s.c ? h('span', s.c, s.t) : document.createTextNode(s.t)); });
        if (caret && i === lines.length - 1) tx.append(h('span', 'tu-caret'));
        row.append(h('span', 'g', String(i + 1)), tx);
        box.append(row);
      });
    }
    var tokCache = {};
    function toks(text, lang) {
      var k = lang + '\u0000' + text;
      return tokCache[k] || (tokCache[k] = tokens(text, lang));
    }
    function draw() {
      if (!P.plan) return;
      var all = total(P.plan);
      var f = frame(P.plan, P.t, vars, reduce);
      // the clock and scrubber move every frame; the stage only when it changes
      var pct = all ? P.t / all * 100 : 0;
      $('tu-fill').style.width = pct + '%';
      $('tu-thumb').style.left = pct + '%';
      $('tu-time').textContent = clock(P.t) + ' / ' + clock(all);
      bar.setAttribute('aria-valuenow', Math.round(pct));
      bar.setAttribute('aria-valuetext', 'step ' + (f.step + 1) + ' of ' + P.plan.length + ', ' + clock(P.t));
      $('tu-prev').disabled = P.ch === 0 && P.t === 0;
      $('tu-next').disabled = P.ch === CHAPTERS.length - 1 && P.t >= all;
      $('tu-next').textContent = P.t >= all && P.ch < CHAPTERS.length - 1 ? 'Next chapter ›' : 'Next ›';
      var key = JSON.stringify(f) + vars.port;
      if (key === P.key) return;
      P.key = key;

      // caption
      $('tu-cap-n').textContent = (f.step + 1) + ' / ' + P.plan.length;
      $('tu-cap-t').textContent = f.cap;

      // which pane the step is about
      var on = f.pane === 'claude' ? 'ide' : f.pane;
      ['ide', 'term', 'app'].forEach(function (k) { $('tu-' + k).classList.toggle('on', k === on); });

      // editor
      var ide = f.ide;
      $('tu-file').textContent = ide ? ide.name : 'editor';
      $('tu-file-ic').textContent = ide ? (ide.lang === 'ts' ? 'ts' : 'py') : '';
      if (ide) paintTokens($('tu-code'), toks(ide.text, ide.lang), ide.n, ide.typing && f.pane !== 'claude');
      else { $('tu-code').textContent = ''; $('tu-code').append(h('div', 'tu-none', 'No file open')); }

      // the editor's Claude Code panel
      var cl = f.claude;
      $('tu-ide-b').classList.toggle('cl', !!cl);
      $('tu-claude').hidden = !cl;
      if (cl) {
        var body = $('tu-cl-b');
        body.textContent = '';
        if (cl.prompt) {
          var q = h('div', 'tu-q', cl.prompt.slice(0, cl.n));
          if (cl.typing) q.append(h('span', 'tu-caret'));
          body.append(q);
        }
        cl.reply.forEach(function (r) {
          var tool = r.charAt(0) === '›';
          var m = h('div', 'tu-a' + (tool ? ' tool' : ''));
          if (!tool) m.append(h('span', 'who', 'claude'));
          m.append(h('span', null, r));
          body.append(m);
        });
        if (!cl.prompt && !cl.reply.length) body.append(h('div', 'tu-none', 'Ask Claude about your code'));
      }

      // terminal
      var tx = $('tu-tx');
      tx.textContent = '';
      f.term.forEach(function (e) {
        var row = h('div', 'cmd');
        row.append(h('span', 'ps', '$ '), document.createTextNode(e.cmd.slice(0, e.n)));
        if (e.typing) row.append(h('span', 'tu-caret'));
        tx.append(row);
        e.out.forEach(function (o) { tx.append(h('div', 'out', o)); });
      });
      if (!f.term.length || !f.term[f.term.length - 1].typing) {
        var idle = h('div', 'cmd');
        idle.append(h('span', 'ps', '$ '));
        if (f.pane === 'term') idle.append(h('span', 'tu-caret'));
        tx.append(idle);
      }
      tx.scrollTop = tx.scrollHeight;

      drawAppPane(f.app);
    }
    function drawAppPane(a) {
      var box = $('tu-appb');
      box.textContent = '';
      $('tu-at-status').classList.toggle('on', a.view === 'status');
      $('tu-at-data').classList.toggle('on', a.view === 'data');
      if (a.view === 'status') {
        var kv = h('div', 'kv');
        var state = h('b'); state.append(h('span', 'pill good', 'running'));
        var rows = [['State', state], ['Address', h('b', null, '127.0.0.1:' + (vars.port || 'PORT'))],
          ['Port', h('b', a.mark === 'port' ? 'mk' : null, vars.port || 'PORT')], ['Project', h('b', null, vars.project || 'local')]];
        rows.forEach(function (r) {
          var l = h('span', r[1].className === 'mk' ? 'mk' : null, r[0]);
          kv.append(l, r[1]);
        });
        box.append(h('div', 'crumbs', 'status'), kv);
        return;
      }
      var cr = h('div', 'crumbs');
      cr.append(document.createTextNode('data › '), h('b', null, a.coll));
      box.append(cr);
      var t = h('table', 'flows'), hr = h('tr');
      hr.append(h('th', null, 'id'));
      a.rows[0][1].forEach(function (f) { hr.append(h('th', null, f[0])); });
      var th = h('thead'); th.append(hr); t.append(th);
      var tb = h('tbody');
      a.rows.forEach(function (r) {
        var tr = h('tr', 'sel');
        tr.append(h('td', 'id', r[0]));
        r[1].forEach(function (f) {
          var td = h('td');
          td.append(h('span', f[1].charAt(0) === '"' ? 'str' : /^-?\d/.test(f[1]) ? 'num' : 'lit', f[1]));
          tr.append(td);
        });
        tb.append(tr);
      });
      t.append(tb);
      box.append(t);
      if (a.light) {
        var n = h('p', 'note good');
        var sp = h('span');
        sp.append(h('b', null, 'Connected: your code wrote to youdaheDB'), document.createTextNode(' · written by ' + sdkName(a.light)));
        n.append(sp);
        box.append(n);
      }
    }

    /* ── code to copy, with the live values ── */
    function drawBlocks() {
      var box = $('tu-blocks');
      box.textContent = '';
      var c = CHAPTERS[P.ch];
      c.blocks.forEach(function (b) {
        var text = fill(b.text, vars).replace(/\n$/, '');
        var wrap = h('section', 'tu-blk');
        var hd = h('div', 'tu-blk-h');
        hd.append(h('span', 'nm', b.label));
        if (b.note) hd.append(h('span', 'pill info', b.note.toLowerCase()));
        hd.append(h('span', 'sp'));
        var cp = h('button', 'btn sm', 'Copy');
        cp.type = 'button';
        cp.setAttribute('aria-label', 'Copy ' + b.label);
        var code = h('div', 'tu-code');
        cp.onclick = function () {
          var done = function (label) { cp.textContent = label; setTimeout(function () { cp.textContent = 'Copy'; }, 1600); };
          var sel = function () {
            var r = document.createRange(); r.selectNodeContents(code);
            var s = getSelection(); s.removeAllRanges(); s.addRange(r);
            done('Selected: press ⌘C');
          };
          if (navigator.clipboard && navigator.clipboard.writeText) navigator.clipboard.writeText(text).then(function () { done('Copied'); }, sel);
          else sel();
        };
        hd.append(cp);
        paintTokens(code, tokens(text, b.lang), text.length, false);
        wrap.append(hd, code);
        box.append(wrap);
      });
      $('tu-port-note').hidden = !!vars.port;
    }

    /* ── the live check ── */
    function setCheck(kind, msg, sub, raw) {
      lastCheck = kind;
      var n = $('tu-chk');
      n.className = 'note' + (kind === 'ok' ? ' good' : kind === 'down' || kind === 'error' ? ' crit' : '');
      n.setAttribute('role', kind === 'down' || kind === 'error' ? 'alert' : 'status');
      $('tu-chk-msg').textContent = msg;
      $('tu-chk-sub').textContent = sub || '';
      $('tu-chk-open').hidden = kind !== 'ok';
      $('tu-chk-open').onclick = function () { api.openDoc('tutorial', 'hello', raw); };
      $('tu-chk-status').hidden = kind !== 'down';
    }
    $('tu-chk-status').onclick = function () { api.setView('status'); };
    // one loop at a time: showing, hiding or the window going to the
    // background starts a new generation and the old loop stops
    var gen = 0;
    function checkOnce(g) {
      if (g !== gen || !shown || document.hidden) return;
      var s = api.snap();
      if (!api.invoke) { setCheck('wait', 'Open this screen in the youdaheDB app to check your connection.'); return; }
      if (!s) { setCheck('wait', 'Waiting for your code…', 'Waiting for the app to report the local server.'); return again(g); }
      if (s.phase !== 'running' || !s.addr) {
        if (s.phase === 'starting') setCheck('wait', 'Waiting for your code…', 'The local server is starting.');
        else setCheck('down', 'The local server isn’t running, so nothing can connect.', s.error || 'Restart it from Status.');
        return again(g);
      }
      if (s.target.kind !== 'local') {
        setCheck('wait', 'A remote project is open.', 'Client.desktop connects to the server on this computer. Open a local project in Projects to check it.');
        return again(g);
      }
      var where = s.local_name;
      api.invoke('db_get', { coll: 'tutorial', id: 'hello' }).then(function (r) { return classify(r, null); }, function (e) { return classify(null, e); })
        .then(function (c) {
          if (g !== gen) return;
          if (c.state === 'ok') setCheck('ok', 'Connected: your code wrote to youdaheDB', 'tutorial / hello in ' + where + ', written by ' + sdkName(c.from), c.raw);
          else if (c.state === 'wait') setCheck('wait', 'Waiting for your code…', 'Looking for the document hello in the collection tutorial in ' + where + ', every 1.5 s.');
          else if (c.state === 'down') setCheck('down', 'Can’t reach the local server.', c.msg);
          else setCheck('error', 'The check failed.', c.msg);
          again(g);
        });
    }
    function again(g) { if (g === gen) pollTimer = setTimeout(function () { checkOnce(g); }, 1500); }
    function startPolling() { stopPolling(); checkOnce(gen); }
    function stopPolling() { gen++; clearTimeout(pollTimer); }
    document.addEventListener('visibilitychange', function () {
      if (document.hidden) { stopPolling(); setPlaying(false); }
      else if (shown) startPolling();
    });

    /* ── from app.js ── */
    function status(s) {
      var port = s && s.addr ? portOf(s.addr) : null;
      var project = s ? s.local_name : null;
      if (port !== vars.port || project !== vars.project) {
        vars.port = port; vars.project = project;
        replan(); drawBlocks(); drawChapters();
      }
    }

    openChapter(0, false);
    setCheck('wait', 'Waiting for your code…');
    return {
      // the view is on screen (or not)
      show: function (on) {
        if (on === shown) return;
        shown = on;
        if (on) { P.key = ''; draw(); startPolling(); }
        else { setPlaying(false); stopPolling(); }
      },
      status: status,
      chapter: function (i) { openChapter(i, false); },
      state: function () { return { ch: P.ch, t: P.t, playing: P.playing, check: lastCheck }; }
    };
  }
})();
