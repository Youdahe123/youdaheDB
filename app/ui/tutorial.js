// The Tutorial screen: short screen recordings of connecting a real project
// to youdaheDB (ui/tutorial/*.mp4, with captions), the steps to copy with
// this computer's port and the app's version filled in, and a live check
// that reads tutorial / hello from the local server every 1.5 s while the
// screen is open.
//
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
  // no top-level await: tsx runs a default (CommonJS) project as CommonJS
  var HELLO_TS = 'import { Client } from "youdahedb";\n\n' +
    'async function main() {\n' +
    '  const db = Client.desktop({PORT});\n' +
    '  await db.upsert("tutorial", "hello", { from: "typescript", ok: true });\n' +
    '  console.log(await db.getDoc("tutorial", "hello"));\n' +
    '  db.close();\n' +
    '}\n' +
    'main();\n';
  var PIP = 'pip install ' + DL + 'youdahedb-{VERSION}-py3-none-any.whl';
  var NPM = 'npm install ' + DL + 'youdahedb-{VERSION}.tgz';
  var PROMPT = 'Use the youdaheDB Python SDK (from youdahedb import Client) to save each signup to a ' +
    '\'signups\' collection. Connect with Client.desktop({PORT}).';

  // A chapter: a card (title, one line, duration) and what opens under it,
  // either a recording (`video`, a path without extension under ui/) with
  // the steps to copy, or a short explanation (`about`) with optional blocks.
  var CHAPTERS = [
    { id: 'python', title: 'Python', line: 'Install the SDK, write four lines, run them.',
      video: 'tutorial/python', dur: '0:29', check: true, blocks: [
        { label: 'Install the Python SDK', note: 'Python 3.9 or newer', lang: 'sh', text: PIP },
        { label: 'Save this as hello.py', lang: 'py', text: HELLO_PY },
        { label: 'Run it', lang: 'sh', text: 'python3 hello.py' }
      ] },
    { id: 'node', title: 'TypeScript / Node', line: 'The same in TypeScript, run with tsx.',
      video: 'tutorial/typescript', dur: '0:36', check: true, blocks: [
        { label: 'Install the Node SDK', note: 'Node 18 or newer, types included', lang: 'sh', text: NPM },
        { label: 'Save this as hello.ts', lang: 'ts', text: HELLO_TS },
        { label: 'Run it', lang: 'sh', text: 'npx tsx hello.ts' }
      ] },
    { id: 'claude', title: 'Let Claude Code write it', line: 'Ask Claude Code to wire it into your project.',
      about: 'Already use Claude Code? Install the Python SDK as in the Python chapter, then paste this prompt ' +
        'in your project. Claude adds the code; read the change before you keep it. Your signups show up in Data, ' +
        'in a collection called signups.',
      blocks: [
        { label: 'Prompt for Claude Code', lang: 'text', text: PROMPT }
      ] },
    { id: 'mcp', title: 'Claude via MCP', line: 'Claude reads your database directly.', badge: 'Next release',
      about: 'The youdaheDB MCP server isn’t in this version yet; it comes in the next release.',
      blocks: [] }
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
    fill: fill, portOf: portOf, tokens: tokens, classify: classify, sdkName: sdkName, mount: mount
  };
  window.YTut = T;

  /* ════════ the screen (runs in the window only) ════════ */
  function mount(api) {
    var $ = function (id) { return document.getElementById(id); };
    var tauriApp = window.__TAURI__ && window.__TAURI__.app;
    var vars = { port: null, version: null };
    var cur = 0, video = null;
    var shown = false, pollTimer = 0, lastCheck = null;

    function h(tag, cls, text) {
      var el = document.createElement(tag);
      if (cls) el.className = cls;
      if (text != null) el.textContent = text;
      return el;
    }

    if (tauriApp && tauriApp.getVersion) {
      tauriApp.getVersion().then(function (ver) { vars.version = ver; drawBlocks(); }).catch(function () { /* the fallback stands */ });
    }

    /* chapter cards */
    function drawChapters() {
      var box = $('tu-chapters');
      box.textContent = '';
      CHAPTERS.forEach(function (c, i) {
        var b = h('button', 'tu-card' + (i === cur ? ' sel' : ''));
        b.type = 'button';
        b.setAttribute('aria-pressed', i === cur);
        var th = h('span', 'tu-thumb');
        if (c.video) {
          var img = h('img');
          img.src = c.video + '.jpg'; img.alt = ''; img.decoding = 'async';
          th.append(img, h('span', 'tu-dur', c.dur));
        } else {
          th.classList.add('txt');
          th.append(h('span', null, c.id === 'claude' ? '› ' + fill(PROMPT, vars).slice(0, 44) + '…' : '› claude mcp add youdahedb'));
        }
        var tx = h('span', 'tu-cd');
        var t = h('span', 'tu-ct', c.title);
        if (c.badge) t.append(h('span', 'pill info', c.badge));
        tx.append(t, h('span', 'tu-cl', c.line));
        b.append(th, tx);
        b.onclick = function () { openChapter(i); };
        box.append(b);
      });
    }

    /* the player: a recording, or the chapter's explanation */
    function drawPlayer() {
      var c = CHAPTERS[cur], box = $('tu-player');
      if (video) { video.pause(); video = null; }
      box.textContent = '';
      box.classList.toggle('vid', !!c.video);
      if (c.video) {
        video = h('video');
        video.controls = true;
        video.preload = 'metadata';
        video.poster = c.video + '.jpg';
        video.setAttribute('playsinline', '');
        video.setAttribute('aria-label', c.title + ' walkthrough, ' + c.dur);
        var src = h('source'); src.src = c.video + '.mp4'; src.type = 'video/mp4';
        var tr = h('track'); tr.kind = 'captions'; tr.srclang = 'en'; tr.label = 'English'; tr.default = true; tr.src = c.video + '.vtt';
        video.append(src, tr);
        // captions on by default, also where `default` alone doesn't show them
        tr.addEventListener('load', function () { if (tr.track) tr.track.mode = 'showing'; });
        if (tr.track) tr.track.mode = 'showing';
        var err = h('p', 'note crit tu-verr', null);
        err.hidden = true;
        err.append(h('span', null, 'This video couldn’t be loaded. The steps below show the same thing.'));
        video.addEventListener('error', function () { err.hidden = false; }, true);
        box.append(video, err);
        var cap = h('p', 'tu-vnote', 'The recording uses port 49299. Yours is ' + (vars.port || 'shown in Status') + '.');
        cap.id = 'tu-vnote';
        box.append(cap);
      } else {
        var card = h('div', 'tu-about');
        var hd = h('h3', null, c.title);
        if (c.badge) hd.append(h('span', 'pill info', c.badge));
        card.append(hd, h('p', null, c.about));
        box.append(card);
      }
    }
    function openChapter(i) {
      cur = i;
      var c = CHAPTERS[i];
      $('tu-crumb').textContent = c.title;
      drawChapters();
      drawPlayer();
      drawBlocks();
      $('tu-check').hidden = !c.check;
    }

    /* ── code to copy, with the live values ── */
    function paintCode(box, text, lang) {
      box.textContent = '';
      var line = h('div', 'ln'), tx = h('span', 'tx'), n = 1;
      line.append(h('span', 'g', '1'), tx);
      box.append(line);
      tokens(text, lang).forEach(function (tk) {
        tk.t.split('\n').forEach(function (part, k) {
          if (k) {
            line = h('div', 'ln'); tx = h('span', 'tx'); n++;
            line.append(h('span', 'g', String(n)), tx);
            box.append(line);
          }
          if (part) tx.append(tk.c ? h('span', tk.c, part) : document.createTextNode(part));
        });
      });
    }
    function drawBlocks() {
      var c = CHAPTERS[cur], box = $('tu-blocks');
      box.textContent = '';
      $('tu-turn').hidden = !c.blocks.length;
      $('tu-turn-h').textContent = c.video ? 'Your turn' : 'Copy the prompt';
      c.blocks.forEach(function (b, i) {
        var text = fill(b.text, vars).replace(/\n$/, '');
        var wrap = h('section', 'tu-blk');
        var hd = h('div', 'tu-blk-h');
        if (c.blocks.length > 1) hd.append(h('span', 'n', String(i + 1)));
        hd.append(h('span', 'nm', b.label));
        if (b.note) hd.append(h('span', 'tu-blk-note', b.note));
        hd.append(h('span', 'sp'));
        var cp = h('button', 'btn sm', 'Copy');
        cp.type = 'button';
        cp.setAttribute('aria-label', 'Copy: ' + b.label);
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
        paintCode(code, text, b.lang);
        wrap.append(hd, code);
        box.append(wrap);
      });
      $('tu-port-note').hidden = !!vars.port || !c.blocks.length;
      var vn = $('tu-vnote');
      if (vn) vn.textContent = 'The recording uses port 49299. Yours is ' + (vars.port || 'shown in Status') + '.';
    }
    function pause() { if (video) video.pause(); }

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
      if (document.hidden) { stopPolling(); pause(); }
      else if (shown) startPolling();
    });

    /* ── from app.js ── */
    function status(s) {
      var port = s && s.addr ? portOf(s.addr) : null;
      var project = s ? s.local_name : null;
      if (port !== vars.port || project !== vars.project) {
        vars.port = port; vars.project = project;
        drawBlocks(); drawChapters();
      }
    }

    openChapter(0);
    setCheck('wait', 'Waiting for your code…');
    return {
      // the view is on screen (or not)
      show: function (on) {
        if (on === shown) return;
        shown = on;
        if (on) startPolling();
        else { pause(); stopPolling(); }
      },
      status: status,
      chapter: function (i) { openChapter(i); },
      state: function () { return { ch: cur, playing: !!(video && !video.paused), check: lastCheck }; }
    };
  }
})();
