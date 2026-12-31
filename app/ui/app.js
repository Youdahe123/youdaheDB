// youdaheDB app window. Everything shown comes from the app's Rust side:
// `status` and `logs` (src-tauri/src/sidecar.rs), and the `db_*` and `kv_*`
// commands, which talk to the server with the engine's own client
// (src-tauri/src/db.rs). Nothing on screen is made up.
(function () {
  'use strict';
  var $ = function (id) { return document.getElementById(id); };
  var tauri = window.__TAURI__ && window.__TAURI__.core;
  var invoke = tauri ? tauri.invoke : null;
  var YJ = window.YJ, YQ = window.YQ;

  // elsewhere the system draws its own title bar above, name included
  if (!YKeys.mac) { $('lights').hidden = true; document.querySelector('.title .name').hidden = true; }

  /* ── helpers ── */
  function h(tag, cls, text) {
    var el = document.createElement(tag);
    if (cls) el.className = cls;
    if (text != null) el.textContent = text;
    return el;
  }
  function btn(label, cls, onclick, title) {
    var b = h('button', 'btn' + (cls ? ' ' + cls : ''), label);
    b.type = 'button';
    if (onclick) b.onclick = onclick;
    if (title) b.title = title;
    return b;
  }
  function text(id, value, dim) {
    var el = $(id);
    el.textContent = value == null || value === '' ? '—' : String(value);
    if (dim !== undefined) el.classList.toggle('dim', !!dim);
  }
  function pill(el, kind, label) {
    el.className = 'pill' + (kind ? ' ' + kind : '');
    el.textContent = label;
  }
  function note(el, kind, msg) {
    el.hidden = !msg;
    el.className = 'note ' + (kind || '') + (el.classList.contains('pad') ? ' pad' : '');
    el.textContent = msg || '';
  }
  function duration(s) {
    if (s < 60) return s + ' s';
    if (s < 3600) return Math.floor(s / 60) + ' min ' + (s % 60) + ' s';
    var hr = Math.floor(s / 3600);
    return hr + ' h ' + Math.floor((s % 3600) / 60) + ' min';
  }
  function ms(v) { return v == null ? null : (v < 10 ? v.toFixed(2) : v.toFixed(1)) + ' ms'; }
  function bytes(n) {
    if (n == null) return null;
    if (n < 1024) return n + ' B';
    var u = ['KiB', 'MiB', 'GiB', 'TiB'], i = -1;
    do { n /= 1024; i++; } while (n >= 1024 && i < u.length - 1);
    return n.toFixed(n < 10 ? 2 : 1) + ' ' + u[i];
  }
  function num(n) { return n.toLocaleString('en-US'); }
  // a server error as the window shows it: its code, then its text verbatim
  function errText(e) {
    if (e && typeof e === 'object' && 'message' in e) return (e.code ? e.code + ': ' : '') + e.message;
    return String(e);
  }
  function call(cmd, args) { return invoke(cmd, args || {}); }
  function typing(e) {
    var t = e.target;
    return t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT' || t.isContentEditable);
  }
  // a new id: time first so new documents sort last, then random
  function newId() {
    var r = new Uint8Array(4);
    crypto.getRandomValues(r);
    return Date.now().toString(36) + Array.from(r, function (b) { return b.toString(16).padStart(2, '0'); }).join('');
  }

  /* ── state ── */
  var S = {
    snap: null,
    key: null,        // which server and login the window talks to
    ready: false,     // that server can be asked now
    projects: [],
    colls: null,      // null: not loaded
    collErr: null,
    coll: null,
    mode: 'all',      // 'all' | 'find'
    find: null,       // {path, cond, label}
    size: 100,
    cursors: [null],  // the `after` of each page visited
    bases: [0],       // the row number each page starts at
    pageNo: 0,
    page: null,       // {rows, next, ms}
    pageErr: null,
    loading: false,
    sel: -1,
    detail: { mode: 'none' },
    indexes: null,
    ixErr: null,
    view: 'data',
    tabs: ['data'],
    lines: []
  };
  var seq = 0; // bumps on every page request, so late answers are dropped

  /* ── views and tabs ── */
  var VIEWS = {
    projects: { glyph: '⌂', name: 'projects' },
    data: { glyph: '{}', name: 'data' },
    query: { glyph: '›_', name: 'query' },
    status: { glyph: '◎', name: 'status' },
    tutorial: { glyph: '▷', name: 'tutorial' }
  };
  var ORDER = ['projects', 'data', 'query', 'status', 'tutorial'];
  var tut = null;     // the Tutorial screen (tutorial.js), mounted at startup
  function setView(v) {
    if (!VIEWS[v]) return;
    S.view = v;
    if (S.tabs.indexOf(v) < 0) S.tabs.push(v);
    ORDER.forEach(function (k) { $('v-' + k).classList.toggle('on', k === v); });
    Array.prototype.forEach.call($('act').querySelectorAll('button[data-view]'), function (b) {
      var on = b.dataset.view === v;
      b.classList.toggle('on', on);
      if (on) b.setAttribute('aria-current', 'page'); else b.removeAttribute('aria-current');
    });
    drawTabs();
    if (v === 'data' && S.ready && !S.coll) {
      if (S.colls && S.colls.length) openColl(S.colls[0]);
      else loadColls();     // code may have made the first one since we looked
    }
    if (v === 'status') refreshDisk();
    if (tut) tut.show(v === 'tutorial');
    chrome();
  }
  function drawTabs() {
    var box = $('tabs');
    box.textContent = '';
    S.tabs.forEach(function (v) {
      var t = h('div', 'tab' + (v === S.view ? ' on' : ''));
      t.setAttribute('role', 'tab');
      t.setAttribute('aria-selected', v === S.view);
      t.tabIndex = 0;
      t.append(h('span', 'ic', VIEWS[v].glyph), h('span', null, v === 'data' && S.coll ? 'data · ' + S.coll : VIEWS[v].name));
      if (S.tabs.length > 1) {
        var x = h('span', 'x', '×');
        x.title = 'Close';
        x.onclick = function (e) { e.stopPropagation(); closeTab(v); };
        t.append(x);
      }
      t.onclick = function () { setView(v); };
      t.onkeydown = function (e) { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); setView(v); } };
      box.append(t);
    });
  }
  function closeTab(v) {
    var i = S.tabs.indexOf(v);
    if (i < 0 || S.tabs.length < 2) return;
    S.tabs.splice(i, 1);
    if (S.view === v) setView(S.tabs[Math.max(0, i - 1)]); else drawTabs();
  }
  Array.prototype.forEach.call($('act').querySelectorAll('button[data-view]'), function (b) {
    b.onclick = function () { setView(b.dataset.view); };
  });

  /* ── chrome: title, crumbs, status bar ── */
  function projName() {
    var s = S.snap;
    if (!s) return 'local';
    if (s.target.kind === 'local') return s.local_name;
    var p = S.projects.find(function (p) { return p.addr === s.target.addr && p.user === (s.target.user || ''); });
    return p ? p.name : s.target.addr;
  }
  function chrome() {
    var name = projName();
    Array.prototype.forEach.call(document.querySelectorAll('.c-proj'), function (el) { el.textContent = name; });
    var detail = S.view === 'data' && S.coll ? S.coll : VIEWS[S.view].name;
    $('t-crumb').textContent = (YKeys.mac ? '— ' : '') + name + ' · ' + detail;
    $('s-coll').textContent = S.view === 'data' && S.coll ? S.coll + ' · page ' + (S.pageNo + 1) : '';
  }

  /* ── status (polled) ── */
  var PHASE = {
    starting: ['info', 'starting', 'fol'],
    running: ['good', 'running', 'ok'],
    stopping: ['warn', 'stopping', 'wn'],
    stopped: ['', 'stopped', 'fol'],
    failed: ['crit', 'stopped', 'bad']
  };
  var pings = [], disks = [], logRate = [], logCount = 0;

  function render(s) {
    S.snap = s;
    var ph = PHASE[s.phase] || PHASE.stopped;
    var local = s.target.kind === 'local';
    var reach = s.health.reachable;

    // the server this window talks to: did it change, or come and go?
    var key = s.local_name + ' ' + s.target.kind + ' ' + (s.target.addr || '') + ' ' + (s.target.user || '');
    var ready = local ? s.phase === 'running' && !!s.addr : true;
    if (local && ready && !reach && s.health.error) ready = false;
    if (!local && !reach && s.health.error) ready = false;
    if (key !== S.key) {
      S.key = key;
      S.ready = ready;
      if (active) cancelQuery();
      $('graph-form').reset();
      $('graph-form').oninput();
      $('g-info').textContent = 'Save both nodes first. Fill in a label and destination to save an edge. Saving replaces existing properties.';
      if (Q) {
        Q.rows = []; Q.next = null;
        $('q-out').textContent = $('q-meta').textContent = '';
        $('q-rbar').hidden = $('q-err').hidden = true;
      }
      resetData();
      if (ready) loadColls();
    } else if (ready !== S.ready) {
      S.ready = ready;
      if (ready) { loadColls(); if (S.coll) { loadPage(); loadIndexes(); } }
      else { drawColls(); drawData(); drawIndexes(); drawDetail(); }
    }

    // node
    var isLocal = local;
    pill($('srv-state'), isLocal ? ph[0] : (reach ? 'good' : 'crit'), isLocal ? ph[1] : (reach ? 'reachable' : 'unreachable'));
    text('srv-addr', isLocal ? s.addr : s.target.addr, !(isLocal ? s.addr : s.target.addr));
    var addr = isLocal ? s.addr : s.target.addr;
    var port = addr && /:(\d+)$/.exec(addr);
    text('srv-port', port ? port[1] : null, !port);
    text('srv-dir', isLocal ? s.data_dir : null, !isLocal);
    $('srv-dir').title = isLocal ? s.data_dir : '';
    text('srv-version', isLocal ? s.version : null, !isLocal || !s.version);
    text('srv-user', s.target.user ? s.target.user + (isLocal ? ' · password saved in app data' : '') : (isLocal ? null : 'no login'), !s.target.user);
    text('srv-up', isLocal && s.uptime_s != null ? duration(s.uptime_s) : null, !(isLocal && s.uptime_s != null));
    if (!isLocal) text('srv-disk', null, true);
    $('srv-pid').textContent = isLocal && s.pid ? 'pid ' + s.pid : (isLocal ? '' : 'remote');
    $('srv-note').hidden = isLocal;
    $('h-server').firstChild.textContent = isLocal ? 'Local node ' : 'Remote node ';

    var busy = s.phase === 'starting' || s.phase === 'stopping';
    $('restart').disabled = busy || !isLocal;
    $('restart').hidden = !isLocal;

    // a stopped or unreachable server is said plainly, never shown as data
    var down = isLocal ? s.phase === 'failed' || s.phase === 'stopped' : !reach && !!s.health.error;
    $('banner').hidden = !(isLocal && s.phase === 'failed');
    if (isLocal && s.phase === 'failed') {
      pill($('banner-pill'), 'crit', 'stopped');
      $('banner-msg').textContent = s.error || 'The server stopped.';
    }
    $('banner-restart').disabled = busy;
    YIntro.server({ phase: s.phase, addr: s.addr, error: s.error });
    if (tut) tut.status(s);   // the bundled server, whichever project is open
    $('st-banner').hidden = !down;
    if (down) {
      pill($('st-pill'), 'crit', isLocal ? 'stopped' : 'unreachable');
      $('st-msg').textContent = isLocal ? (s.error || 'The local server isn’t running.') : (s.health.error || 'The server doesn’t answer.');
      $('st-restart').hidden = !isLocal;
      $('st-restart').disabled = busy;
    }

    // connection
    $('conn-kind').textContent = local ? 'local' : 'remote';
    text('conn-addr', s.target.addr ? s.target.addr + (s.target.user ? ' as ' + s.target.user : '') : null, !s.target.addr);
    var waiting = local && s.phase !== 'running';
    pill($('conn-state'), reach ? 'good' : waiting ? '' : 'crit',
      reach ? 'yes' : waiting ? 'waiting for the server' : 'no' + (s.health.error ? ' · ' + s.health.error : ''));
    $('conn-state').title = s.health.error || '';
    text('conn-ping', reach ? ms(s.health.ping_ms) : null, !reach);
    text('conn-proto', s.health.protocol ? 'v' + s.health.protocol : null, !s.health.protocol);
    $('conn-tls').classList.toggle('dim', s.target.loopback);
    $('conn-tls').textContent = s.target.loopback ? 'none · loopback only' : 'none · readable on the network';

    // charts: real samples only; a gap when the server didn't answer
    pings.push(reach ? s.health.ping_ms : null);
    if (pings.length > 60) pings.shift();
    $('ch-ping-v').textContent = reach ? ms(s.health.ping_ms) : 'no answer';
    spark($('ch-ping'), pings, 'var(--blue)');

    drawProjects();

    // status bar
    $('s-where').textContent = '◉ ' + projName();
    $('s-phase').textContent = local ? 'server ' + ph[1] : (reach ? 'connected' : 'unreachable') + (s.target.loopback ? '' : ' · no TLS');
    $('s-addr').textContent = s.target.addr || '';
    $('s-ping').textContent = reach && s.health.ping_ms != null ? 'ping ' + ms(s.health.ping_ms) : '';
    $('s-version').textContent = local && s.version ? 'youdahedb-server ' + s.version : '';
    $('c-addr').textContent = s.target.addr ? '· ' + s.target.addr : '';
    $('t-who').textContent = s.target.user || '';
    chrome();
  }

  function spark(svg, data, color) {
    svg.textContent = '';
    var vals = data.filter(function (v) { return v != null; });
    var ns = 'http://www.w3.org/2000/svg';
    if (!vals.length) {
      var t = document.createElementNS(ns, 'text');
      t.setAttribute('x', 2); t.setAttribute('y', 40); t.setAttribute('class', 'nodata');
      t.textContent = 'no samples yet';
      svg.append(t);
      return;
    }
    var max = Math.max.apply(null, vals), min = Math.min.apply(null, vals);
    if (max === min) { max += 1; min = Math.max(0, min - 1); }
    var n = Math.max(data.length, 2), d = '', segs = [];
    data.forEach(function (v, i) {
      if (v == null) { if (d) segs.push(d); d = ''; return; }
      var x = (i / (n - 1)) * 200, y = 66 - ((v - min) / (max - min)) * 60;
      d += (d ? 'L' : 'M') + x.toFixed(1) + ' ' + y.toFixed(1);
    });
    if (d) segs.push(d);
    segs.forEach(function (p) {
      var first = /^M([\d.]+)/.exec(p)[1], last = /([\d.]+) [\d.]+$/.exec(p)[1];
      var fill = document.createElementNS(ns, 'path');
      fill.setAttribute('d', p + 'L' + last + ' 70L' + first + ' 70Z');
      fill.setAttribute('fill', color); fill.setAttribute('fill-opacity', '.12'); fill.setAttribute('stroke', 'none');
      var line = document.createElementNS(ns, 'path');
      line.setAttribute('d', p);
      line.setAttribute('fill', 'none'); line.setAttribute('stroke', color); line.setAttribute('stroke-width', '1.5');
      line.setAttribute('vector-effect', 'non-scaling-stroke');
      svg.append(fill, line);
    });
  }

  var lastDisk = 0;
  function refreshDisk() {
    if (!invoke || !S.snap || S.snap.target.kind !== 'local') {
      $('ch-disk-v').textContent = 'local only';
      spark($('ch-disk'), [], 'var(--orange)');
      return;
    }
    lastDisk = Date.now();
    call('data_dir_bytes').then(function (n) {
      disks.push(n);
      if (disks.length > 60) disks.shift();
      text('srv-disk', bytes(n), false);
      $('ch-disk-v').textContent = bytes(n);
      spark($('ch-disk'), disks, 'var(--orange)');
    }).catch(function (e) {
      text('srv-disk', 'can’t read: ' + e, true);
    });
  }

  // shown when this page isn't running inside the app (opened in a browser)
  function offline(err) {
    pill($('srv-state'), 'crit', 'no app');
    $('banner').hidden = false;
    pill($('banner-pill'), 'crit', 'not connected');
    $('banner-msg').textContent = err || 'This window runs inside the youdaheDB app. Start it with cargo tauri dev (see app/README.md).';
    $('banner-restart').hidden = true;
    $('restart').disabled = true;
    $('connect').disabled = true;
    $('s-phase').textContent = 'not connected to the app';
    pill($('conn-state'), 'crit', 'no');
    S.ready = false;
    S.offlineMsg = err || 'This window runs inside the youdaheDB app; opened on its own it has no server to talk to.';
    YIntro.server({ phase: 'offline', error: $('banner-msg').textContent });
    drawProjects();
    drawData();
  }

  /* ── logs ── */
  var lastSeq = 0, tab = 'logs';
  function stamp(t) {
    var d = new Date(t);
    return d.toTimeString().slice(0, 8) + '.' + String(d.getMilliseconds()).padStart(3, '0');
  }
  function lineEl(l) {
    var row = h('div');
    row.append(h('span', 'ts', stamp(l.ms)), ' ', h('span', 'lv ' + l.level, l.level), ' ', h('span', 'src', l.src), ' ', document.createTextNode(l.msg));
    row.title = l.msg;
    return row;
  }
  function isProblem(l) { return l.level === 'WARN' || l.level === 'ERROR'; }
  function shown(l) { return tab === 'logs' || isProblem(l); }
  function drawLogs(fresh, added) {
    var box = $('logs');
    var atEnd = box.scrollTop + box.clientHeight >= box.scrollHeight - 4;
    if (fresh) box.textContent = '';
    var add = (fresh ? S.lines : added || []).filter(shown);
    if (box.querySelector('.empty') && add.length) box.textContent = '';
    add.forEach(function (l) { box.appendChild(lineEl(l)); });
    while (box.children.length > 500) box.removeChild(box.firstChild);
    if (!box.children.length) box.appendChild(h('div', 'empty', tab === 'logs' ? 'No output yet.' : 'No problems.'));
    if (atEnd || fresh) box.scrollTop = box.scrollHeight;
    var probs = S.lines.filter(isProblem);
    $('prob-n').textContent = probs.length ? String(probs.length) : '';
    $('prob-badge').hidden = !probs.length;
    $('prob-badge').textContent = probs.length > 99 ? '99+' : String(probs.length);
    $('log-n').textContent = S.lines.length + (S.lines.length === 1 ? ' line' : ' lines');
    // the status view's recent problems
    var st = $('st-probs');
    st.textContent = '';
    probs.slice(-20).forEach(function (l) { st.appendChild(lineEl(l)); });
    if (!probs.length) st.appendChild(h('div', 'empty', 'No warnings or errors since the app started.'));
    $('st-prob-n').textContent = probs.length ? probs.length + ' since the app started' : '';
  }
  // 'tour' is the first-launch walkthrough (intro.js), a tab of its own
  function setLogTab(t) {
    tab = t;
    ['logs', 'problems', 'tour'].forEach(function (k) {
      $('pt-' + k).classList.toggle('on', t === k);
      $('pt-' + k).setAttribute('aria-selected', t === k);
    });
    $('logs').hidden = t === 'tour';
    $('tour').hidden = t !== 'tour';
    drawLogs(true);
  }
  $('pt-logs').onclick = function () { setLogTab('logs'); };
  $('pt-problems').onclick = function () { setLogTab('problems'); };

  /* ── poll ── */
  var failures = 0, tick = 0;
  function poll() {
    Promise.all([call('status'), call('logs', { after: lastSeq })]).then(function (r) {
      failures = 0;
      var fresh = r[1];
      if (fresh.length) {
        lastSeq = fresh[fresh.length - 1].seq;
        S.lines = S.lines.concat(fresh).slice(-1000);
        logCount += fresh.length;
        drawLogs(false, fresh);
      }
      render(r[0]);
      if (++tick % 10 === 0) {
        logRate.push(logCount); logCount = 0;
        if (logRate.length > 60) logRate.shift();
        $('ch-logs-v').textContent = String(logRate[logRate.length - 1]);
        spark($('ch-logs'), logRate, 'var(--green)');
      }
      if (S.view === 'status' && Date.now() - lastDisk > 10000) refreshDisk();
    }).catch(function (e) {
      if (++failures >= 3) offline('The app stopped answering: ' + e);
    }).then(function () { setTimeout(poll, 1000); });
  }

  /* ── projects ── */
  function loadProjects() {
    return call('projects').then(function (list) {
      S.projects = list;
      $('proj-err').hidden = true;
      drawProjects();
      chrome();
    }).catch(function (e) { note($('proj-err'), 'crit', 'Couldn’t read the saved projects: ' + e); });
  }
  function current(p) {
    var t = S.snap && S.snap.target;
    if (!t) return !p;
    if (!p) return t.kind === 'local';
    return t.kind === 'remote' && t.addr === p.addr && (t.user || '') === p.user;
  }
  function stateOf(p) {
    var s = S.snap;
    if (!s) return ['', invoke ? 'starting' : 'no app', 'fol'];
    if (!current(p)) return ['', p ? 'saved' : (PHASE[s.phase] || PHASE.stopped)[1], p ? 'fol' : (PHASE[s.phase] || PHASE.stopped)[2]];
    if (!p) { var ph = PHASE[s.phase] || PHASE.stopped; return [ph[0], ph[1], ph[2]]; }
    return s.health.reachable ? [s.target.loopback ? 'good' : 'warn', s.target.loopback ? 'connected' : 'connected · no TLS', s.target.loopback ? 'ok' : 'wn'] : ['crit', 'unreachable', 'bad'];
  }
  function drawProjects() {
    // sidebar
    var tree = $('tree-projects');
    tree.textContent = '';
    var all = [null].concat(S.projects);
    all.forEach(function (p) {
      var st = stateOf(p);
      var it = h('button', 'it' + (current(p) ? ' sel' : ''));
      it.type = 'button';
      it.append(h('span', 'dot ' + st[2]), h('span', 'nm', p ? p.name : (S.snap ? S.snap.local_name : 'Local')), h('span', 'r', st[1]));
      it.title = p ? p.addr + (p.user ? ' as ' + p.user : '') : 'The server bundled with this app';
      it.onclick = function () { openProject(p); };
      tree.append(it);
    });
    var add = h('button', 'it add');
    add.type = 'button';
    add.append(h('span', 'g', '+'), h('span', 'nm', 'Add project'));
    add.onclick = function () { setView('projects'); $('f-addr').focus(); };
    tree.append(add);

    // projects view
    var rows = $('proj-rows');
    rows.textContent = '';
    all.forEach(function (p) {
      var st = stateOf(p);
      var tr = h('tr', current(p) ? 'cur' : '');
      var s = S.snap;
      tr.append(
        h('td', null, p ? p.name : (S.snap ? S.snap.local_name : 'Local')),
        h('td', 'v', p ? p.addr : (s && s.addr ? s.addr + ' · bundled' : 'bundled server')),
        h('td', 'v dim', p ? (p.user ? p.user + (p.saved_password ? ' · password saved' : '') : 'no login') : (s && s.user ? s.user : '—')));
      var stc = h('td'); var pl = h('span'); pill(pl, st[0], current(p) ? 'current · ' + st[1] : st[1]); stc.append(pl);
      tr.append(stc);
      var act = h('td', 'acts');
      if (!current(p)) act.append(btn('Open', 'sm', function () { openProject(p); }));
      if (p) {
        var rm = btn('Remove', 'sm danger', null, 'Forget this project (the server and its data are untouched)');
        rm.onclick = function () {
          if (rm.dataset.armed) {
            call('project_remove', { id: p.id }).then(function () {
              if (current(p)) return call('use_local').then(loadProjects);
              return loadProjects();
            }).catch(function (e) { note($('proj-err'), 'crit', String(e)); });
          } else {
            rm.dataset.armed = '1'; rm.textContent = 'Confirm remove';
            setTimeout(function () { delete rm.dataset.armed; rm.textContent = 'Remove'; }, 4000);
          }
        };
        act.append(' ', rm);
      }
      tr.append(act);
      rows.append(tr);
    });
    $('proj-n').textContent = all.length + (all.length === 1 ? ' project' : ' projects');
  }
  function loadLocal(selected) {
    return call('local_databases').then(function (names) {
      var select = $('local-select');
      select.textContent = '';
      names.forEach(function (name) { select.append(new Option(name, name)); });
      select.value = selected || 'local';
    });
  }
  function localError(e) {
    $('proj-err').textContent = errText(e);
    $('proj-err').hidden = false;
  }
  if (invoke) loadLocal().catch(localError);
  function switchLocal(create) {
    var name = create ? $('local-name').value.trim() : $('local-select').value;
    var controls = Array.from($('local-form').elements);
    controls.forEach(function (el) { el.disabled = true; });
    $('proj-err').hidden = true;
    call('switch_database', { name: name, create: create }).then(function () {
      $('local-name').value = '';
      return Promise.all([call("status").then(render), loadLocal(name)]);
    }).catch(localError).finally(function () {
      controls.forEach(function (el) { el.disabled = false; });
    });
  }
  $('local-form').onsubmit = function (e) { e.preventDefault(); switchLocal(true); };
  $('local-open').onclick = function () { switchLocal(false); };

  var pwFor = null;
  function openProject(p) {
    $('proj-err').hidden = true;
    if (!p && current(p)) { setView('data'); return; }
    if (!p) { call('use_local').catch(localError); $('pw-form').hidden = true; return; }
    if (current(p)) { setView('data'); return; }
    call('project_open', { id: p.id, password: null }).then(function () {
      $('pw-form').hidden = true;
    }).catch(function (e) {
      if (String(e) === 'NEED_PASSWORD') {
        pwFor = p;
        setView('projects');
        $('pw-who').textContent = p.user + '@' + p.addr;
        $('pw-form').hidden = false;
        $('pw-in').value = '';
        $('pw-in').focus();
      } else {
        setView('projects');
        note($('proj-err'), 'crit', 'Couldn’t open ' + p.name + ': ' + e);
      }
    });
  }
  $('pw-form').addEventListener('submit', function (e) {
    e.preventDefault();
    if (!pwFor) return;
    var p = pwFor;
    call('project_open', { id: p.id, password: $('pw-in').value }).then(function () {
      $('pw-form').hidden = true; $('pw-in').value = ''; pwFor = null;
      setView('data');
    }).catch(function (err) { note($('proj-err'), 'crit', 'Couldn’t open ' + p.name + ': ' + err); });
  });
  $('pw-cancel').onclick = function () { $('pw-form').hidden = true; pwFor = null; };

  function looksLocal(addr) {
    var host = addr.trim().replace(/:\d+$/, '').replace(/^\[|\]$/g, '').toLowerCase();
    return host === '' || host === 'localhost' || host === '::1' || /^127\./.test(host);
  }
  $('f-addr').addEventListener('input', function () { $('f-warn').hidden = looksLocal(this.value); });
  $('connect-form').addEventListener('submit', function (e) {
    e.preventDefault();
    var addr = $('f-addr').value.trim();
    if (!addr) { note($('f-result'), 'crit', 'Enter an address, like 127.0.0.1:7878.'); $('f-addr').focus(); return; }
    $('connect').disabled = true;
    note($('f-result'), '', 'Connecting to ' + addr + '…');
    call('project_add', {
      name: $('f-name').value, addr: addr, user: $('f-user').value.trim(),
      password: $('f-pass').value, remember: $('f-remember').checked
    }).then(function () {
      $('f-pass').value = ''; $('f-name').value = '';
      note($('f-result'), 'good', 'Connected to ' + addr + ' and saved it as a project.');
      return loadProjects();
    }).catch(function (err) { note($('f-result'), 'crit', 'Couldn’t connect: ' + err); })
      .then(function () { $('connect').disabled = false; });
  });

  function restart() {
    $('restart').disabled = true;
    $('banner-restart').disabled = true;
    $('st-restart').disabled = true;
    call('restart_server').catch(function (e) {
      $('banner').hidden = false;
      pill($('banner-pill'), 'crit', 'restart failed');
      $('banner-msg').textContent = errText(e);
    });
  }
  $('restart').onclick = restart;
  $('banner-restart').onclick = restart;
  $('st-restart').onclick = restart;

  /* ── collections ── */
  function resetData() {
    seq++;
    S.loading = false;
    S.colls = null; S.collErr = null; S.coll = null; S.page = null; S.pageErr = null;
    S.indexes = null; S.ixErr = null; S.sel = -1; S.detail = { mode: 'none' }; S.mode = 'all'; S.find = null;
    S.cursors = [null]; S.bases = [0]; S.pageNo = 0;
    drawColls(); drawData(); drawIndexes(); drawDetail(); drawTabs();
  }
  function loadColls() {
    var project = S.key;
    return call('db_collections').then(function (list) {
      if (project !== S.key) return;
      S.colls = list; S.collErr = null;
      if (S.coll && list.indexOf(S.coll) < 0) list = S.colls = list.concat([S.coll]).sort();
      drawColls();
      if (!S.coll && list.length && S.view === 'data') openColl(list[0]);
      else drawData();
    }).catch(function (e) {
      if (project !== S.key) return;
      S.collErr = errText(e);
      drawColls(); drawData();
    });
  }
  function drawColls() {
    var tree = $('tree-colls');
    tree.textContent = '';
    $('coll-n').textContent = S.colls ? String(S.colls.length) : '';
    if (!S.ready) {
      tree.append(h('div', 'it note', S.snap ? 'not connected' : 'waiting for the server'));
      return;
    }
    if (S.collErr) { var it0 = h('div', 'it note', 'couldn’t list them'); it0.title = S.collErr; tree.append(it0); return; }
    if (!S.colls) { tree.append(h('div', 'it note', 'loading…')); return; }
    S.colls.forEach(function (c) {
      var it = h('button', 'it' + (c === S.coll ? ' sel' : ''));
      it.type = 'button';
      it.append(h('span', 'g', '{}'), h('span', 'nm', c));
      it.onclick = function () { setView('data'); openColl(c); };
      tree.append(it);
    });
    var add = h('button', 'it add');
    add.type = 'button';
    add.append(h('span', 'g', '+'), h('span', 'nm', 'New collection'));
    add.onclick = function () { setView('data'); newDoc(true); };
    tree.append(add);
  }
  function openColl(c) {
    S.coll = c; S.mode = 'all'; S.find = null;
    S.cursors = [null]; S.bases = [0]; S.pageNo = 0; S.sel = -1;
    S.detail = { mode: 'none' };
    setMode('all', true);
    drawColls(); drawTabs(); drawDetail(); chrome();
    loadPage();
    loadIndexes();
  }

  /* ── documents table ── */
  function loadPage() {
    if (!S.coll || !S.ready) { drawData(); return; }
    var my = ++seq;
    S.loading = true; S.pageErr = null;
    drawPager();
    var after = S.cursors[S.pageNo];
    var p = S.mode === 'find' && S.find
      ? call('db_find', { coll: S.coll, path: S.find.path, cond: S.find.cond, after: after, limit: S.size })
      : call('db_docs', { coll: S.coll, after: after, limit: S.size });
    p.then(function (page) {
      if (my !== seq) return;
      S.page = page;
      if (S.sel >= page.rows.length) S.sel = page.rows.length - 1;
    }).catch(function (e) {
      if (my !== seq) return;
      S.page = null; S.pageErr = e;
    }).then(function () {
      if (my !== seq) return;
      S.loading = false;
      drawData();
      chrome();
    });
  }
  function columns(rows) {
    var cols = [], seen = Object.create(null);
    rows.forEach(function (r) {
      r.f = r.f || YJ.fields(r[1]);
      r.f.forEach(function (f) { if (!seen[f[0]] && cols.length < 8) { seen[f[0]] = 1; cols.push(f[0]); } });
    });
    return cols;
  }
  function drawData() {
    var head = $('d-head'), body = $('d-rows'), empty = $('d-empty');
    head.textContent = ''; body.textContent = '';
    $('d-crumb').textContent = S.coll || 'no collection';
    $('d-crumb-mode').textContent = S.mode === 'find' && S.find ? '· ' + S.find.label : '';
    var canWrite = S.ready && !!S.coll;
    $('d-new').disabled = !S.ready;
    $('d-refresh').disabled = !canWrite;
    $('m-find').disabled = !canWrite;
    $('m-all').disabled = !canWrite;

    function show(title, msg, actions) {
      empty.hidden = false; empty.textContent = '';
      empty.append(h('b', null, title), document.createTextNode(msg || ''));
      if (actions) { var r = h('div', 'btnrow'); actions.forEach(function (a) { r.append(a); }); empty.append(r); }
    }
    empty.hidden = true;
    if (!S.ready) {
      show('Not connected', S.offlineMsg || (S.snap && S.snap.target.kind === 'remote'
        ? 'The server doesn’t answer' + (S.snap.health.error ? ': ' + S.snap.health.error : '') + '. Nothing is shown until it’s back.'
        : 'The local server isn’t running. Nothing is shown until it’s back.'),
        S.snap && S.snap.target.kind === 'local' && S.snap.phase === 'failed' ? [btn('Restart server', 'pri', restart)] : null);
      drawPager();
      return;
    }
    if (S.collErr) { show('Couldn’t list the collections', S.collErr, [btn('Try again', '', loadColls)]); drawPager(); return; }
    if (!S.colls) { show('Loading collections…'); drawPager(); return; }
    if (!S.coll) {
      show('No collections yet', 'A collection is created by inserting its first document.', [btn('New collection', 'pri', function () { newDoc(true); })]);
      drawPager();
      return;
    }
    if (S.pageErr) {
      var e = S.pageErr;
      var building = e && e.code === 'INDEX_BUILDING';
      show(building ? 'The index is still being built' : 'Couldn’t load documents', errText(e), [btn('Try again', '', loadPage)]);
      drawPager();
      return;
    }
    if (!S.page) { show(S.loading ? 'Loading…' : ''); drawPager(); return; }
    var rows = S.page.rows;
    if (!rows.length) {
      if (S.mode === 'find') show('No documents match', S.find ? S.find.label : '');
      else if (S.pageNo > 0) show('No more documents', 'The documents after this point were deleted.', [btn('First page', '', firstPage)]);
      else show('This collection is empty', 'Its documents were deleted; the collection stays listed.', [btn('New document', 'pri', function () { newDoc(false); })]);
      drawPager();
      return;
    }
    var cols = columns(rows);
    var tr = h('tr');
    var th0 = h('th', 'idx', '#'); tr.append(th0, h('th', null, 'id'));
    cols.forEach(function (c) { tr.append(h('th', null, c)); });
    head.append(tr);
    var base = S.bases[S.pageNo] || 0;
    var frag = document.createDocumentFragment();
    rows.forEach(function (r, i) {
      var row = h('tr', i === S.sel ? 'sel' : '');
      row.dataset.i = i;
      row.append(h('td', 'idx', String(base + i + 1)), h('td', 'id', r[0]));
      var byName = {};
      r.f.forEach(function (f) { byName[f[0]] = f[1]; });
      cols.forEach(function (c) {
        var cv = YJ.cell(byName[c]);
        var td = h('td');
        td.append(h('span', cv[1], cv[1] === 'none' ? '' : cv[0]));
        if (cv[1] !== 'none') td.title = byName[c].length > 400 ? byName[c].slice(0, 400) + '…' : byName[c];
        row.append(td);
      });
      frag.append(row);
    });
    body.append(frag);
    drawPager();
  }
  $('d-rows').addEventListener('click', function (e) {
    var tr = e.target.closest('tr');
    if (!tr) return;
    select(+tr.dataset.i);
    $('d-wrap').focus({ preventScroll: true });
  });
  $('d-rows').addEventListener('dblclick', function (e) {
    var tr = e.target.closest('tr');
    if (tr) { select(+tr.dataset.i); editDoc('edit'); }
  });
  function select(i) {
    if (!S.page || i < 0 || i >= S.page.rows.length) return;
    S.sel = i;
    Array.prototype.forEach.call($('d-rows').children, function (tr, k) { tr.classList.toggle('sel', k === i); });
    var tr = $('d-rows').children[i];
    if (tr) tr.scrollIntoView({ block: 'nearest' });
    var r = S.page.rows[i];
    showDoc(r[0], r[1]);
  }
  function drawPager() {
    var has = S.ready && !!S.coll && !!S.page;
    $('d-first').disabled = !has || S.pageNo === 0 || S.loading;
    $('d-prev').disabled = !has || S.pageNo === 0 || S.loading;
    $('d-next').disabled = !has || !S.page.next || S.loading;
    var meta = '';
    if (S.loading) meta = 'loading…';
    else if (has) {
      var n = S.page.rows.length, base = S.bases[S.pageNo] || 0;
      meta = n ? 'rows ' + num(base + 1) + '–' + num(base + n) : 'no rows';
      meta += ' · page ' + (S.pageNo + 1) + (S.page.next ? ' · more after' : ' · last page') + ' · ' + ms(S.page.ms);
    }
    $('d-meta').textContent = meta;
  }
  function nextPage() {
    if (!S.page || !S.page.next || S.loading) return;
    S.cursors[S.pageNo + 1] = S.page.next;
    S.bases[S.pageNo + 1] = (S.bases[S.pageNo] || 0) + S.page.rows.length;
    S.pageNo++; S.sel = -1;
    loadPage();
  }
  function prevPage() {
    if (S.pageNo === 0 || S.loading) return;
    S.pageNo--; S.sel = -1;
    loadPage();
  }
  function firstPage() { S.pageNo = 0; S.sel = -1; loadPage(); }
  $('d-next').onclick = nextPage;
  $('d-prev').onclick = prevPage;
  $('d-first').onclick = firstPage;
  $('d-refresh').onclick = function () { loadPage(); loadIndexes(); };
  $('d-size').onchange = function () {
    S.size = +this.value;
    S.cursors = [null]; S.bases = [0]; S.pageNo = 0; S.sel = -1;
    loadPage();
  };
  $('d-wrap').addEventListener('keydown', function (e) {
    var n = S.page ? S.page.rows.length : 0;
    if (e.key === 'ArrowDown') { e.preventDefault(); select(Math.min(n - 1, S.sel + 1)); }
    else if (e.key === 'ArrowUp') { e.preventDefault(); select(Math.max(0, S.sel - 1)); }
    else if (e.key === 'Home') { e.preventDefault(); select(0); }
    else if (e.key === 'End') { e.preventDefault(); select(n - 1); }
    else if (e.key === 'ArrowRight' || e.key === 'PageDown') { e.preventDefault(); nextPage(); }
    else if (e.key === 'ArrowLeft' || e.key === 'PageUp') { e.preventDefault(); prevPage(); }
    else if (e.key === 'Enter' && S.sel >= 0) { e.preventDefault(); editDoc('edit'); }
    else if ((e.key === 'Delete' || e.key === 'Backspace') && S.sel >= 0) { e.preventDefault(); askDelete(); }
  });

  /* ── find by index ── */
  function setMode(m, quiet) {
    S.mode = m;
    $('m-all').classList.toggle('on', m === 'all');
    $('m-find').classList.toggle('on', m === 'find');
    $('m-all').setAttribute('aria-pressed', m === 'all');
    $('m-find').setAttribute('aria-pressed', m === 'find');
    $('find-form').hidden = m !== 'find';
    if (quiet) return;
    if (m === 'all') {
      S.find = null; S.cursors = [null]; S.bases = [0]; S.pageNo = 0; S.sel = -1;
      loadPage();
    } else {
      drawFindPaths();
      $('fi-v1').focus();
    }
  }
  $('m-all').onclick = function () { setMode('all'); };
  $('m-find').onclick = function () { setMode('find'); };
  function drawFindPaths() {
    var sel = $('fi-path'), keep = sel.value;
    sel.textContent = '';
    var ix = S.indexes || [];
    ix.forEach(function (x) {
      var st = state(x);
      var o = h('option', null, x.path + (st.state === 'ready' ? '' : ' (' + st.state + ')'));
      o.value = x.path;
      o.disabled = st.state !== 'ready';
      sel.append(o);
    });
    if (keep) sel.value = keep;
    var ready = ix.some(function (x) { return state(x).state === 'ready'; });
    $('fi-hint').textContent = !S.indexes ? 'loading indexes…' : !ix.length ? 'No indexes yet: add one on the right to search by a field.' : !ready ? 'Wait for an index to be ready.' : '';
    sel.disabled = !ready;
  }
  $('fi-op').onchange = function () {
    var between = this.value === 'between';
    $('fi-and').hidden = !between; $('fi-v2').hidden = !between;
    $('fi-v1').placeholder = between ? 'lower value' : '36, "London", true';
  };
  // a find value as JSON: JSON if it is, else a bare word is a string
  function jsonValue(s) {
    s = s.trim();
    try { JSON.parse(s); return s; } catch (e) { return JSON.stringify(s); }
  }
  $('find-form').addEventListener('submit', function (e) {
    e.preventDefault();
    var path = $('fi-path').value, op = $('fi-op').value, v1 = $('fi-v1').value, v2 = $('fi-v2').value;
    if (!path) { $('fi-hint').textContent = 'Pick an indexed field.'; return; }
    if (!v1.trim()) { $('fi-hint').textContent = 'Enter a value.'; $('fi-v1').focus(); return; }
    var cond, label;
    if (op === '=') { cond = { op: 'eq', value: jsonValue(v1) }; label = path + ' = ' + jsonValue(v1); }
    else if (op === 'between') {
      if (!v2.trim()) { $('fi-hint').textContent = 'Enter the upper value.'; $('fi-v2').focus(); return; }
      cond = { op: 'range', lower: jsonValue(v1), lower_inclusive: true, upper: jsonValue(v2), upper_inclusive: true };
      label = jsonValue(v1) + ' ≤ ' + path + ' ≤ ' + jsonValue(v2);
    } else {
      var low = op[0] === '>';
      cond = { op: 'range', lower: low ? jsonValue(v1) : null, lower_inclusive: op === '>=', upper: low ? null : jsonValue(v1), upper_inclusive: op === '<=' };
      label = path + ' ' + op + ' ' + jsonValue(v1);
    }
    $('fi-hint').textContent = '';
    S.find = { path: path, cond: cond, label: label };
    S.cursors = [null]; S.bases = [0]; S.pageNo = 0; S.sel = -1;
    loadPage();
  });

  /* ── indexes ── */
  function state(x) {
    try { return JSON.parse(x.state); } catch (e) { return { state: x.state }; }
  }
  var ixTimer = null;
  function loadIndexes() {
    clearTimeout(ixTimer);
    var coll = S.coll, project = S.key;
    if (!coll || !S.ready) { drawIndexes(); return; }
    call('db_indexes', { coll: coll }).then(function (list) {
      if (project !== S.key || coll !== S.coll) return;
      S.indexes = list; S.ixErr = null;
    }).catch(function (e) {
      if (project !== S.key || coll !== S.coll) return;
      // a collection with no documents yet has no indexes to list
      S.indexes = null; S.ixErr = errText(e);
    }).then(function () {
      if (project !== S.key || coll !== S.coll) return;
      drawIndexes();
      if (S.mode === 'find') drawFindPaths();
      // building and dropping indexes change on their own: watch them
      if ((S.indexes || []).some(function (x) { var s = state(x).state; return s === 'building' || s === 'dropping'; }))
        ixTimer = setTimeout(loadIndexes, 1000);
    });
  }
  var PILL = { ready: 'good', building: 'info', failed: 'crit', dropping: 'warn' };
  function drawIndexes() {
    var box = $('ix-list');
    box.textContent = '';
    $('ix-form').hidden = !S.coll || !S.ready;
    $('ix-err').hidden = true;
    if (!S.coll) { $('ix-n').textContent = ''; box.append(h('div', 'ixrow none', 'Open a collection to see its indexes.')); return; }
    if (S.ixErr) { note($('ix-err'), 'crit', S.ixErr); $('ix-n').textContent = ''; return; }
    if (!S.indexes) { box.append(h('div', 'ixrow none', 'loading…')); return; }
    $('ix-n').textContent = S.indexes.length + ' of 16';
    if (!S.indexes.length) box.append(h('div', 'ixrow none', 'No indexes. Index a field to find documents by it.'));
    S.indexes.forEach(function (x) {
      var st = state(x);
      var row = h('div', 'ixrow');
      var pl = h('span'); pill(pl, PILL[st.state] || '', st.state);
      var drop = btn('Drop', 'sm danger', null, 'Drop this index (documents stay)');
      drop.disabled = st.state === 'dropping' || !S.ready;
      drop.onclick = function () {
        if (!drop.dataset.armed) {
          drop.dataset.armed = '1'; drop.textContent = 'Confirm';
          setTimeout(function () { delete drop.dataset.armed; drop.textContent = 'Drop'; }, 4000);
          return;
        }
        drop.disabled = true;
        call('db_drop_index', { coll: S.coll, path: x.path }).then(loadIndexes)
          .catch(function (e) { note($('ix-err'), 'crit', 'Couldn’t drop ' + x.path + ': ' + errText(e)); drop.disabled = false; });
      };
      row.append(h('span', 'p', x.path), pl, drop);
      if (st.reason) row.append(h('span', 'why', st.reason));
      box.append(row);
    });
  }
  $('ix-form').addEventListener('submit', function (e) {
    e.preventDefault();
    var path = $('ix-path').value.trim();
    if (!path) { $('ix-path').focus(); return; }
    call('db_create_index', { coll: S.coll, path: path }).then(function () {
      $('ix-path').value = '';
      loadIndexes();
    }).catch(function (err) { note($('ix-err'), 'crit', 'Couldn’t add an index on ' + path + ': ' + errText(err)); });
  });

  /* ── document detail: view, edit, patch, new ── */
  function editor(textValue, opts) {
    opts = opts || {};
    var wrap = h('div', 'editor json' + (opts.readOnly ? ' view-only' : ''));
    var gutter = h('div', 'gutter');
    var cw = h('div', 'codewrap');
    var pre = h('pre', 'code hl');
    pre.setAttribute('aria-hidden', opts.readOnly ? 'false' : 'true');
    cw.append(pre);
    var ta = null;
    function paint(v) {
      pre.innerHTML = YJ.highlight(v) + '\n';
      var n = v.split('\n').length, g = '';
      for (var i = 1; i <= n; i++) g += i + '\n';
      gutter.textContent = g;
    }
    if (!opts.readOnly) {
      ta = h('textarea', 'code ta');
      ta.spellcheck = false;
      ta.setAttribute('aria-label', opts.label || 'JSON');
      ta.value = textValue;
      ta.addEventListener('input', function () { paint(ta.value); });
      ta.addEventListener('scroll', function () { pre.style.transform = 'translateX(' + -ta.scrollLeft + 'px)'; });
      ta.addEventListener('keydown', function (e) {
        if ((e.metaKey || e.ctrlKey) && (e.key === 's' || e.key === 'Enter')) { e.preventDefault(); if (opts.onSave) opts.onSave(); }
        else if (e.key === 'Escape') { e.preventDefault(); if (opts.onCancel) opts.onCancel(); }
      });
      cw.append(ta);
    }
    paint(textValue);
    wrap.append(gutter, cw);
    return { el: wrap, get: function () { return ta ? ta.value : textValue; }, focus: function () { if (ta) ta.focus(); }, ta: ta };
  }

  function showDoc(id, raw) {
    S.detail = { mode: 'view', id: id, raw: raw, ms: null, gone: false };
    drawDetail();
    // read it again: the page may be older than the document
    var coll = S.coll;
    call('db_get', { coll: coll, id: id }).then(function (r) {
      if (S.detail.mode !== 'view' || S.detail.id !== id || S.coll !== coll) return;
      if (r.value == null) S.detail.gone = true;
      else { S.detail.raw = r.value; S.detail.ms = r.ms; }
      drawDetail();
    }).catch(function () { /* the page's copy stays; errors show on actions */ });
  }
  function editDoc(mode) {
    if (S.detail.mode !== 'view' && S.detail.mode !== 'edit' && S.detail.mode !== 'patch') return;
    if (S.detail.gone) return;
    S.detail.mode = mode; S.detail.err = null;
    drawDetail();
  }
  function newDoc(newColl) {
    if (!S.ready) return;
    if (!newColl && !S.coll) newColl = true;
    S.detail = { mode: 'new', newColl: !!newColl, err: null };
    drawDetail();
  }
  $('d-new').onclick = function () { newDoc(false); };

  function askDelete() {
    if (S.detail.mode !== 'view' || S.detail.gone) return;
    S.detail.confirm = true;
    drawDetail();
  }
  function afterWrite(id, raw) {
    // keep the row where it is on the page, with its new content
    if (S.page) {
      S.page.rows.forEach(function (r) { if (r[0] === id) { r[1] = raw; r.f = null; } });
      drawData();
    }
  }
  function drawDetail() {
    var d = S.detail, body = $('dd-body');
    body.textContent = '';
    $('dd-id').textContent = d.id || '';
    $('dd-id').title = d.id || '';
    var titles = { none: 'Document', view: 'Document', edit: 'Edit document', patch: 'Patch document', 'new': d.newColl ? 'New collection' : 'New document' };
    $('dd-h').textContent = titles[d.mode];
    var errEl = h('p', 'note crit pad'); errEl.hidden = true;
    function fail(e) { note(errEl, 'crit', errText(e)); }

    if (d.mode === 'none') {
      body.append(h('div', 'msgline', !S.ready ? 'Not connected.' : S.coll ? 'Select a document to see it here. ↑ ↓ move, Enter edits, ← → change page.' : 'Open a collection, or create one with its first document.'));
      return;
    }
    if (d.mode === 'view') {
      if (d.gone) body.append(h('p', 'note warn pad', 'This document was deleted after the page loaded.'));
      var view = editor(YJ.pretty(d.raw), { readOnly: true });
      body.append(view.el);
      body.append(h('div', 'meta', num(new TextEncoder().encode(d.raw).length) + ' bytes stored' + (d.ms != null ? ' · read in ' + ms(d.ms) : '')));
      var row = h('div', 'btnrow');
      var ed = btn('Edit', '', function () { editDoc('edit'); }, 'Replace the whole document  Enter');
      var pa = btn('Patch', '', function () { editDoc('patch'); }, 'Change some fields with a merge patch');
      var cp = btn('Copy JSON', '', function () {
        navigator.clipboard.writeText(d.raw).then(function () { cp.textContent = 'Copied'; setTimeout(function () { cp.textContent = 'Copy JSON'; }, 1200); });
      });
      var del = btn('Delete', 'danger', askDelete, 'Delete this document  ⌫');
      ed.disabled = pa.disabled = del.disabled = d.gone || !S.ready;
      row.append(ed, pa, cp, del);
      body.append(row);
      if (d.confirm) {
        var c = h('div', 'confirm');
        var q = h('span');
        q.append('Delete ', h('b', 'mono', d.id), '? This can’t be undone.');
        c.append(q);
        var yes = btn('Delete', 'danger', function () {
          yes.disabled = true;
          call('db_delete', { coll: S.coll, id: d.id }).then(function (existed) {
            var i = S.page ? S.page.rows.findIndex(function (r) { return r[0] === d.id; }) : -1;
            if (i >= 0) S.page.rows.splice(i, 1);
            S.detail = { mode: 'none' };
            drawData();
            if (S.page && S.page.rows.length) select(Math.min(i < 0 ? 0 : i, S.page.rows.length - 1));
            else drawDetail();
            $('d-meta').textContent += existed ? ' · deleted ' + d.id : ' · ' + d.id + ' was already gone';
            $('d-wrap').focus({ preventScroll: true });
          }).catch(function (e) { yes.disabled = false; fail(e); });
        });
        var no = btn('Cancel', '', function () { d.confirm = false; drawDetail(); });
        c.append(yes, no);
        body.append(c);
        yes.focus();
      }
      body.append(errEl);
      return;
    }
    if (d.mode === 'edit' || d.mode === 'patch') {
      var patch = d.mode === 'patch';
      var ed2 = editor(patch ? '{\n  \n}' : YJ.pretty(d.raw), { label: patch ? 'Merge patch' : 'Document JSON', onSave: save, onCancel: cancel });
      if (patch) body.append(h('div', 'msgline', 'A merge patch (RFC 7396): the fields you list are set, null removes one, the rest stay as they are.'));
      body.append(ed2.el);
      var r2 = h('div', 'btnrow');
      var sv = btn(patch ? 'Apply patch' : 'Save', 'pri', save, YKeys.fix('⌘S'));
      r2.append(sv, btn('Cancel', '', cancel, 'Esc'));
      body.append(r2, errEl);
      ed2.focus();
      if (patch) { ed2.ta.selectionStart = ed2.ta.selectionEnd = 4; }
      function cancel() { S.detail.mode = 'view'; S.detail.err = null; drawDetail(); $('d-wrap').focus({ preventScroll: true }); }
      function save() {
        sv.disabled = true;
        var coll = S.coll, id = d.id, json = ed2.get();
        var p = patch
          ? call('db_patch', { coll: coll, id: id, patch: json })
          : call('db_replace', { coll: coll, id: id, json: json }).then(function () { return call('db_get', { coll: coll, id: id }); }).then(function (r) { return r.value; });
        p.then(function (raw) {
          if (raw == null) { S.detail = { mode: 'none' }; drawDetail(); return; }
          afterWrite(id, raw);
          S.detail = { mode: 'view', id: id, raw: raw };
          drawDetail();
          $('d-wrap').focus({ preventScroll: true });
        }).catch(function (e) { sv.disabled = false; fail(e); });
      }
      return;
    }
    if (d.mode === 'new') {
      var form = h('div', 'form');
      var lc = h('label', null, 'Collection'), ic = h('input', 'in mono');
      ic.id = 'nd-coll'; lc.htmlFor = 'nd-coll';
      ic.value = d.newColl ? '' : S.coll || '';
      ic.placeholder = 'e.g. users';
      ic.readOnly = !d.newColl;
      ic.spellcheck = false;
      var li = h('label', null, 'Id'), ii = h('input', 'in mono');
      ii.id = 'nd-id'; li.htmlFor = 'nd-id';
      ii.value = newId(); ii.spellcheck = false;
      form.append(lc, ic, li, ii);
      body.append(form);
      var ed3 = editor('{\n  \n}', { label: 'New document JSON', onSave: insert, onCancel: cancelNew });
      body.append(ed3.el);
      body.append(h('div', 'meta', d.newColl ? 'Names are 1 to 64 of A-Z a-z 0-9 _ -. The collection exists once its first document is in.' : 'The id must be new in this collection. The generated one sorts after older ones.'));
      var r3 = h('div', 'btnrow');
      var ins = btn('Insert', 'pri', insert, YKeys.fix('⌘S'));
      r3.append(ins, btn('Cancel', '', cancelNew, 'Esc'));
      body.append(r3, errEl);
      if (d.newColl) ic.focus(); else { ed3.focus(); ed3.ta.selectionStart = ed3.ta.selectionEnd = 4; }
      [ic, ii].forEach(function (el) {
        el.addEventListener('keydown', function (e) {
          if (e.key === 'Escape') cancelNew();
          if ((e.metaKey || e.ctrlKey) && (e.key === 's' || e.key === 'Enter')) { e.preventDefault(); insert(); }
        });
      });
      function cancelNew() { S.detail = { mode: 'none' }; drawDetail(); }
      function insert() {
        var coll = ic.value.trim(), id = ii.value, json = ed3.get();
        if (!coll) { note(errEl, 'crit', 'Enter a collection name.'); ic.focus(); return; }
        if (!id) { note(errEl, 'crit', 'Enter an id.'); ii.focus(); return; }
        ins.disabled = true;
        call('db_insert', { coll: coll, id: id, json: json }).then(function () {
          return call('db_get', { coll: coll, id: id });
        }).then(function (r) {
          var raw = r.value;
          if (coll !== S.coll) {
            openColl(coll);
            loadColls();
          } else loadPage();
          if (raw != null) S.detail = { mode: 'view', id: id, raw: raw };
          drawDetail();
        }).catch(function (e) { ins.disabled = false; fail(e); });
      }
    }
  }

  /* ── query editor ── */
  var HKEY = 'youdahedb.query.history';
  var history = [];
  try { history = JSON.parse(localStorage.getItem(HKEY) || '[]'); } catch (e) { history = []; }
  var qta = $('q-text'), qhl = $('q-hl');
  qta.value = localStorage.getItem('youdahedb.query.text') || YKeys.fix('# one query per line; ⌘↵ runs the line at the cursor\ncollections\n');
  function qpaint() {
    qhl.innerHTML = YQ.highlight(qta.value);
    var n = qta.value.split('\n').length, g = '';
    for (var i = 1; i <= n; i++) g += i + '\n';
    $('q-gutter').textContent = g;
  }
  qta.addEventListener('input', function () { qpaint(); localStorage.setItem('youdahedb.query.text', qta.value); });
  qta.addEventListener('scroll', function () { qhl.style.transform = 'translateX(' + -qta.scrollLeft + 'px)'; });
  qta.addEventListener('keydown', function (e) {
    if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') { e.preventDefault(); runQuery(); }
  });
  $('q-run').onclick = function () { runQuery(); };
  qpaint();

  var Q = { cmd: null, rows: [], kind: null, next: null, as: 'table', ms: 0, line: '' };
  function currentLine() {
    var v = qta.value, at = qta.selectionStart;
    var start = v.lastIndexOf('\n', at - 1) + 1, end = v.indexOf('\n', at);
    if (end < 0) end = v.length;
    var line = v.slice(start, end), lineNo = v.slice(0, start).split('\n').length;
    // on an empty or comment line, run the nearest query above it
    var lines = v.split('\n');
    for (var i = lineNo - 1; i >= 0 && !/^\s*[^\s#]/.test(lines[i]); i--) { /* walk up */ }
    if (i >= 0 && i !== lineNo - 1) { line = lines[i]; lineNo = i + 1; }
    return { text: line, no: lineNo };
  }
  // Without `from` the message isn't about one place, so nothing is marked.
  function qerror(line, no, msg, from, to) {
    var el = $('q-err');
    el.hidden = false; el.textContent = '';
    // an error replaces the last results: they answered another query
    $('q-rbar').hidden = true; $('q-out').textContent = '';
    var src = h('span', 'src', line + '\n'), at = from != null;
    var mark = at ? line.slice(0, from).replace(/[^\t]/g, ' ') + '^'.repeat(Math.max(1, to - from)) + ' ' : '';
    el.append(h('span', null, 'line ' + no + (at ? ', col ' + (Array.from(line.slice(0, from)).length + 1) : '') + '\n'), src, document.createTextNode(mark), h('span', 'msg', msg));
  }
  function edgeMode() { return !!($('g-label').value || $('g-dst').value); }
  $('graph-form').oninput = function () {
    $('g-label').required = $('g-dst').required = edgeMode();
    $('g-save').textContent = edgeMode() ? 'Save edge' : 'Save node';
  };
  $('graph-form').onsubmit = function (e) {
    e.preventDefault();
    var project = S.key, info = $('g-info'), graph = $('g-name').value, node = $('g-node').value;
    var edge = edgeMode() ? [$('g-label').value, $('g-dst').value] : null;
    if (!S.ready) { info.textContent = 'Connect to a database first.'; return; }
    $('g-save').disabled = true;
    call('graph_save', { graph: graph, node: node, edge: edge, props: $('g-props').value }).then(function () {
      if (project !== S.key) return;
      info.textContent = (edge ? 'Edge' : 'Node') + ' saved. Try traverse ' + graph + ' ' + JSON.stringify(node) + ' 2 both';
    }).catch(function (e) { if (project === S.key) info.textContent = errText(e); })
      .finally(function () { $('g-save').disabled = false; });
  };

  var active = 0, nextQuery = 0;
  function idle() {
    active = 0;
    $('q-run').disabled = $('q-more').disabled = false;
    $('q-cancel').hidden = true;
  }
  function cancelQuery() {
    if (!active) return;
    call('cancel_query', { queryId: active }).catch(function (e) { console.error(e); });
    idle();
    $('q-meta').textContent = 'Cancelled';
  }
  $('q-cancel').onclick = cancelQuery;
  function runQuery(more) {
    if (active) return;
    if (!more) {
      var cur = currentLine();
      var line = cur.text;
      var cmd = YQ.parse(line);
      $('q-err').hidden = true;
      if (cmd.empty) { $('q-meta').textContent = 'nothing to run on this line'; return; }
      if (cmd.error) { qerror(line, cur.no, cmd.error, cmd.from, cmd.to); $('q-meta').textContent = ''; return; }
      if (!S.ready) { qerror(line, cur.no, 'not connected to a server'); return; }
      Q = { cmd: cmd, rows: [], next: null, as: Q.as, ms: 0, line: line.trim(), lineNo: cur.no, pages: 0 };
      addHistory(Q.line);
    }
    var c = Q.cmd, after = Q.next, p;
    var id = active = ++nextQuery;
    function read(command, args) { return call(command, Object.assign({ queryId: id }, args)); }
    $('q-cancel').hidden = !!c.write;
    if (!more) { $('q-out').textContent = ''; $('q-rbar').hidden = true; }
    switch (c.op) {
      case 'sql': p = read('db_sql', { statement: c.statement }).then(function (r) {
        if (id === active && c.write) {
          loadColls();
          if (S.coll) { loadPage(); loadIndexes(); }
        }
        return { kind: 'sql', rows: r.rows.map(function (raw) { return [null, raw]; }),
          stats: ' · ' + num(r.scanned) + ' scanned' + (c.write ? ' · ' + num(r.affected) + ' affected' : '') };
      }); break;
      case 'traverse': p = read('graph_walk', { walk: c }).then(function (r) {
        return { rows: r.rows, kind: 'paths', stats: ' · ' + num(r.visits) + ' visits' + (r.stopped ? ' · truncated (' + r.stopped + ')' : '') };
      }); break;
      case 'collections': p = read('db_collections').then(function (l) { return { rows: l.map(function (n) { return [n]; }), kind: 'names' }; }); break;
      case 'indexes': p = read('db_indexes', { coll: c.coll }).then(function (l) { return { rows: l.map(function (x) { return [x.path, x.state]; }), kind: 'indexes' }; }); break;
      case 'docget': p = read('db_get', { coll: c.coll, id: c.id }).then(function (r) { return { rows: r.value == null ? [] : [[c.id, r.value]], kind: 'docs', ms: r.ms }; }); break;
      case 'doclist': p = read('db_docs', { coll: c.coll, after: after != null ? after : c.after, limit: c.limit }).then(function (r) { return { rows: r.rows, next: r.next, kind: 'docs', ms: r.ms }; }); break;
      case 'find': p = read('db_find', { coll: c.coll, path: c.path, cond: c.cond, after: after, limit: c.limit }).then(function (r) { return { rows: r.rows, next: r.next, kind: 'docs', ms: r.ms }; }); break;
      case 'get': p = read('kv_get', { key: c.key }).then(function (r) { return { rows: r.value == null ? [] : [[c.key, r.value]], kind: 'kv', ms: r.ms }; }); break;
      case 'scan': p = read('kv_scan', { start: after != null ? after : c.start, end: c.end, limit: c.limit }).then(function (r) { return { rows: r.rows, next: r.next, kind: 'kv', ms: r.ms }; }); break;
    }
    var t0 = performance.now();
    $('q-run').disabled = true; $('q-more').disabled = true;
    $('q-meta').textContent = 'running…';
    p.then(function (r) {
      if (id !== active) return;
      Q.stats = r.stats || "";
      Q.kind = r.kind;
      Q.rows = Q.rows.concat(r.rows);
      Q.next = r.next || null;
      Q.ms += r.ms != null ? r.ms : performance.now() - t0;
      Q.pages++;
      drawResults();
      if (!more) ask.ran();
    }).catch(function (e) {
      if (id !== active) return;
      var at = c.op === 'sql' && e && e.message ? YQ.locate(c.statement, e.message) : null;
      if (at) qerror(c.statement, Q.lineNo, at.message, at.from, at.to);
      else qerror(c.statement || Q.line, Q.lineNo, errText(e));
      $('q-meta').textContent = '';
    }).finally(function () { if (id === active) idle(); });
  }
  function drawResults() {
    $('q-rbar').hidden = false;
    $('q-more').hidden = !Q.next;
    $('q-as-table').classList.toggle('on', Q.as === 'table');
    $('q-as-json').classList.toggle('on', Q.as === 'json');
    $('q-as-table').setAttribute('aria-pressed', Q.as === 'table');
    $('q-as-json').setAttribute('aria-pressed', Q.as === 'json');
    $('q-meta').textContent = num(Q.rows.length) + (Q.rows.length === 1 ? ' row' : ' rows') + (Q.next ? ' · more available' : '') + ' · ' + ms(Q.ms) + (Q.pages > 1 ? ' over ' + Q.pages + ' pages' : '') + Q.stats;
    var out = $('q-out');
    out.textContent = '';
    if (!Q.rows.length) { out.append(h('div', 'empty-state', Q.kind === 'sql' ? (Q.cmd.write ? 'Statement completed.' : 'No rows match.') : Q.kind === 'docs' || Q.kind === 'kv' ? 'No rows match.' : 'Nothing here yet.')); return; }
    if (Q.as === 'json') {
      var pre = h('pre', 'json-out'), parts = [];
      if (Q.kind === 'sql') parts = Q.rows.map(function (r) { return r[1]; });
      else if (Q.kind === 'docs') parts = Q.rows.map(function (r) { return '{"id":' + JSON.stringify(r[0]) + ',"doc":' + r[1] + '}'; });
      else if (Q.kind === 'paths') parts = Q.rows.map(function (r) { return JSON.stringify({ node: r[0], path: r[1] }); });
      else if (Q.kind === 'kv') parts = Q.rows.map(function (r) { return '{"key":' + JSON.stringify(r[0]) + ',"value":' + JSON.stringify(r[1]) + '}'; });
      else if (Q.kind === 'indexes') parts = Q.rows.map(function (r) { return '{"path":' + JSON.stringify(r[0]) + ',"state":' + r[1] + '}'; });
      else parts = Q.rows.map(function (r) { return JSON.stringify(r[0]); });
      pre.innerHTML = YJ.highlight(YJ.pretty('[' + parts.join(',') + ']'));
      out.append(pre);
      return;
    }
    var t = h('table', 'results'), th = h('tr'), cols;
    if (Q.kind === 'docs' || Q.kind === 'sql') {
      cols = columns(Q.rows);
      if (Q.kind === 'docs') th.append(h('th', null, 'id'));
      cols.forEach(function (c) { th.append(h('th', null, c)); });
    } else if (Q.kind === 'kv') th.append(h('th', null, 'key'), h('th', null, 'value'));
    else if (Q.kind === 'paths') th.append(h('th', null, 'node'), h('th', null, 'path'));
    else if (Q.kind === 'indexes') th.append(h('th', null, 'path'), h('th', null, 'state'));
    else th.append(h('th', null, 'collection'));
    var thead = h('thead'); thead.append(th); t.append(thead);
    var tb = h('tbody');
    Q.rows.forEach(function (r) {
      var tr = h('tr');
      if (Q.kind === 'docs' || Q.kind === 'sql') {
        if (Q.kind === 'docs') tr.append(h('td', null, r[0]));
        var by = Object.create(null); r.f.forEach(function (f) { by[f[0]] = f[1]; });
        cols.forEach(function (c) { var cv = YJ.cell(by[c]); var td = h('td'); td.append(h('span', cv[1], cv[1] === 'none' ? '' : cv[0])); tr.append(td); });
      } else if (Q.kind === 'indexes') {
        var st = state({ state: r[1] });
        var td = h('td'); var pl = h('span'); pill(pl, PILL[st.state] || '', st.state + (st.reason ? ' · ' + st.reason : '')); td.append(pl);
        tr.append(h('td', null, r[0]), td);
      } else r.forEach(function (v) { var td = h('td', null, v); td.title = v.length > 400 ? v.slice(0, 400) + '…' : v; tr.append(td); });
      tb.append(tr);
    });
    t.append(tb);
    out.append(t);
  }
  $('q-as-table').onclick = function () { Q.as = 'table'; drawResults(); };
  $('q-as-json').onclick = function () { Q.as = 'json'; drawResults(); };
  $('q-more').onclick = function () { if (Q.next) runQuery(true); };

  function addHistory(line) {
    history = history.filter(function (x) { return x !== line; });
    history.unshift(line);
    history = history.slice(0, 30);
    localStorage.setItem(HKEY, JSON.stringify(history));
    drawHistory();
  }
  function drawHistory() {
    var box = $('tree-history');
    box.textContent = '';
    if (!history.length) { box.append(h('div', 'it note', 'queries you run show here')); return; }
    history.forEach(function (q) {
      var it = h('button', 'it hist');
      it.type = 'button';
      it.append(h('span', 'g', '›'), h('span', 'nm', q));
      it.title = q;
      it.onclick = function () {
        setView('query');
        var v = qta.value.replace(/\n+$/, '');
        qta.value = (v ? v + '\n' : '') + q + '\n';
        qpaint();
        localStorage.setItem('youdahedb.query.text', qta.value);
        qta.focus();
        qta.selectionStart = qta.selectionEnd = qta.value.length - 1;
      };
      box.append(it);
    });
  }
  drawHistory();

  /* ── links, the update banner, the first launch ── */
  // a fixed address by name, in the system browser (open_link, intro.rs)
  function openLink(name) {
    if (invoke) invoke('open_link', { name: name }).catch(function (e) { console.error(e); });
  }
  $('s-feedback').onclick = function () { openLink('feedback'); };
  $('s-discord').onclick = function () { openLink('discord'); };

  // Is a newer version on the download page? Asked on every launch and every
  // 6 h after, never when turned off in ⌘K. With no answer nothing shows, and
  // it asks again in 10 minutes. Dismissing hides that version. "Check for
  // updates now" always says what it found.
  var UPDATE_EVERY = 6 * 3600 * 1000, UPDATE_RETRY = 10 * 60 * 1000, updRetry = 0, updAsk = 0, updNow = false;
  var UKEY = 'youdahedb.update.dismissed', ULAST = 'youdahedb.update.last',
    UOFF = 'youdahedb.update.off';
  function store(k, v) {
    try { if (v === undefined) return localStorage.getItem(k); if (v === null) localStorage.removeItem(k); else localStorage.setItem(k, v); }
    catch (e) { /* no storage: this launch only */ }
    return null;
  }
  function updatesOn() { return store(UOFF) !== '1'; }
  function banner(msg, version) {
    $('upd-msg').textContent = msg;
    $('upd').dataset.version = version || '';
    $('upd-dl').hidden = !version;
    $('upd').hidden = false;
  }
  function checkUpdate(now) {
    if (!invoke || (!now && (!updatesOn() || updNow))) return; // "now" is still asking: its answer does for both
    updNow = !!now;
    clearTimeout(updRetry);
    var ask = ++updAsk;
    if (now) banner('Checking for updates…');
    invoke('update_check').then(function (u) {
      store(ULAST, String(Date.now()));
      if (ask !== updAsk) return; // a later check answers for this one
      updNow = false;
      var v = u && u.version;
      if (v && (now || (updatesOn() && store(UKEY) !== v))) banner('youdaheDB v' + v + ' is out', v);
      else if (now) banner('You’re on the latest version.');
    }, function () {
      if (ask !== updAsk) return;
      updNow = false;
      if (now) banner('Couldn’t check for updates. Are you online?');
      updRetry = setTimeout(function () { checkUpdate(); }, UPDATE_RETRY);
    });
  }
  function toggleUpdates() {
    if (updatesOn()) { store(UOFF, '1'); clearTimeout(updRetry); $('upd').hidden = true; }
    else { store(UOFF, null); checkUpdate(); }
  }
  $('upd-dl').onclick = function () { openLink('download'); };
  $('upd-x').onclick = function () {
    $('upd').hidden = true;
    updAsk++; updNow = false; // an answer still on its way doesn't bring it back
    if ($('upd').dataset.version) store(UKEY, $('upd').dataset.version);
  };

  // The first launch after install opens the Tutorial once the intro and its
  // walkthrough have ended (intro.js calls this when the walkthrough is
  // finished or closed, also after Replay intro).
  var FIRST_KEY = 'youdahedb.tutorial.shown';
  function firstLaunch() {
    try {
      if (localStorage.getItem(FIRST_KEY)) return;
      localStorage.setItem(FIRST_KEY, '1');
    } catch (e) { return; }
    setView('tutorial');
  }

  // what's new, once after an update; decided here, before checkUpdate()
  // or the first launch save anything
  var news = YNews.mount({ store: store, answer: function (q, then) { ask.open(q, then); } });
  // the question card; `ran` counts queries that worked
  var ask = YAsk.mount({
    store: store,
    send: function (q, message, email) {
      if (!invoke) return Promise.reject('Not connected to the app.');
      return invoke('send_feedback', { question: q, message: message, email: email });
    },
    busy: function () { return !invoke || YIntro.open() || news.open() || !$('pt-tour-wrap').hidden; }
  });

  /* ── ⌘K: go to a collection or a view ── */
  var pick = 0, picks = [];
  function searchItems(q) {
    q = q.trim().toLowerCase();
    var items = [];
    ORDER.forEach(function (v) { items.push({ label: VIEWS[v].name, k: 'view', go: function () { setView(v); } }); });
    (S.colls || []).forEach(function (c) { items.push({ label: c, k: 'collection', go: function () { setView('data'); openColl(c); } }); });
    [null].concat(S.projects).forEach(function (p) { items.push({ label: p ? p.name : (S.snap ? S.snap.local_name : 'Local'), k: 'project', go: function () { openProject(p); } }); });
    items.push({ label: 'Open tutorial', k: 'help', go: function () { setView('tutorial'); } });
    items.push({ label: 'Replay intro', k: 'help', go: function () { YIntro.replay(); } });
    items.push({ label: 'What’s new', k: 'help', go: news.show });
    items.push({ label: 'Join the Discord', k: 'help', go: function () { openLink('discord'); } });
    items.push({ label: 'Send feedback', k: 'help', go: function () { openLink('feedback'); } });
    items.push({ label: 'Check for updates now', k: 'help', go: function () { checkUpdate(true); } });
    items.push({ label: 'Check for updates on its own: ' + (updatesOn() ? 'on (turn off)' : 'off (turn on)'), k: 'setting', go: toggleUpdates });
    return items.filter(function (it) { return !q || it.label.toLowerCase().indexOf(q) >= 0; }).slice(0, 40);
  }
  function drawSearch() {
    var list = $('search-list');
    picks = searchItems($('search-in').value);
    list.textContent = '';
    list.hidden = false;
    if (!picks.length) { list.append(h('div', 'none', 'Nothing matches.')); return; }
    pick = Math.min(pick, picks.length - 1);
    picks.forEach(function (it, i) {
      var b = h('button', i === pick ? 'on' : '');
      b.type = 'button';
      b.setAttribute('role', 'option');
      b.setAttribute('aria-selected', i === pick);
      b.tabIndex = -1;
      b.append(h('span', null, it.label), h('span', 'k', it.k));
      b.onmousedown = function (e) { e.preventDefault(); go(i); };
      list.append(b);
    });
  }
  function go(i) {
    var it = picks[i];
    closeSearch();
    if (it) it.go();
  }
  function closeSearch() { $('search-list').hidden = true; $('search-in').value = ''; $('search-in').blur(); }
  $('search-in').addEventListener('focus', function () { pick = 0; drawSearch(); });
  $('search-in').addEventListener('input', function () { pick = 0; drawSearch(); });
  $('search-in').addEventListener('blur', function () { $('search-list').hidden = true; });
  $('search-in').addEventListener('keydown', function (e) {
    if (e.key === 'ArrowDown') { e.preventDefault(); pick = Math.min(picks.length - 1, pick + 1); drawSearch(); }
    else if (e.key === 'ArrowUp') { e.preventDefault(); pick = Math.max(0, pick - 1); drawSearch(); }
    else if (e.key === 'Enter') { e.preventDefault(); go(pick); }
    else if (e.key === 'Escape') { e.preventDefault(); closeSearch(); }
  });

  /* ── keys ── */
  document.addEventListener('keydown', function (e) {
    if (YIntro.open() || news.open()) return;     // these cover the app
    var mod = e.metaKey || e.ctrlKey;
    if (mod && e.key.toLowerCase() === 'k') { e.preventDefault(); $('search-in').focus(); return; }
    if (mod && /^[1-5]$/.test(e.key)) { e.preventDefault(); setView(ORDER[+e.key - 1]); return; }
    if (typing(e) || mod || e.altKey) return;
    if (S.view === 'data') {
      if (e.key === 'n') { e.preventDefault(); newDoc(false); }
      else if (e.key === 'r') { e.preventDefault(); loadPage(); loadIndexes(); }
      else if (e.key === '/') { e.preventDefault(); setMode('find'); }
    }
  });

  // explorer groups fold like the dashboard's
  $('tree').addEventListener('click', function (e) {
    var g = e.target.closest('.grp');
    if (g) { g.classList.toggle('closed'); g.setAttribute('aria-expanded', !g.classList.contains('closed')); }
  });

  // the Tutorial screen reads the local server's state and documents
  // through the same commands; it opens what its check finds in Data
  tut = YTut.mount({
    invoke: invoke, setView: setView, blocked: function () { return YIntro.open(); },
    snap: function () { return S.snap; },
    openDoc: function (c, id, raw) {
      setView('data');
      if (S.colls && S.colls.indexOf(c) < 0) loadColls();
      openColl(c);
      if (raw != null) showDoc(id, raw);
    }
  });
  setView('data');
  drawLogs(true);
  drawData(); drawColls(); drawIndexes(); drawDetail(); drawProjects();
  // Show the local welcome and intro (intro.js) on every launch, while the server starts.
  YIntro.init({ setView: setView, setLogTab: setLogTab, restart: restart, invoke: invoke, toured: firstLaunch, news: news.first });
  if (invoke) { loadProjects(); poll(); checkUpdate(); setInterval(function () { checkUpdate(); }, UPDATE_EVERY); } else offline();
})();
