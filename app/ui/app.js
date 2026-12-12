// youdaheDB app window. Everything shown comes from the app's Rust side
// (src-tauri/src/sidecar.rs) through `status` and `logs`; nothing is made up.
(function () {
  'use strict';
  var $ = function (id) { return document.getElementById(id); };
  var tauri = window.__TAURI__ && window.__TAURI__.core;
  var invoke = tauri ? tauri.invoke : null;

  // macOS draws its own traffic lights over the title bar; elsewhere the
  // window has native decorations and the space isn't needed
  if (!/Mac/.test(navigator.platform || navigator.userAgent)) $('lights').hidden = true;

  function text(id, value, dim) {
    var el = $(id);
    el.textContent = value == null || value === '' ? '—' : String(value);
    if (dim !== undefined) el.classList.toggle('dim', !!dim);
  }
  function pill(el, kind, label) {
    el.className = 'pill' + (kind ? ' ' + kind : '');
    el.textContent = label;
  }
  function duration(s) {
    if (s < 60) return s + ' s';
    if (s < 3600) return Math.floor(s / 60) + ' min ' + (s % 60) + ' s';
    var h = Math.floor(s / 3600);
    return h + ' h ' + Math.floor((s % 3600) / 60) + ' min';
  }
  function ms(v) { return v == null ? null : (v < 10 ? v.toFixed(2) : v.toFixed(1)) + ' ms'; }

  var PHASE = {
    starting: ['info', 'starting', 'fol'],
    running: ['good', 'running', 'ok'],
    stopping: ['warn', 'stopping', 'wn'],
    stopped: ['', 'stopped', 'fol'],
    failed: ['crit', 'stopped', 'bad']
  };

  /* ── status ── */
  function render(s) {
    var ph = PHASE[s.phase] || PHASE.stopped;
    var local = s.target.kind === 'local';

    pill($('srv-state'), ph[0], ph[1]);
    text('srv-addr', s.addr, !s.addr);
    text('srv-dir', s.data_dir, false);
    $('srv-dir').title = s.data_dir;
    text('srv-version', s.version, !s.version);
    text('srv-user', s.user ? s.user + ' · password saved in app data' : null, !s.user);
    text('srv-up', s.uptime_s == null ? null : duration(s.uptime_s), s.uptime_s == null);
    text('srv-ping', local && s.health.reachable ? ms(s.health.ping_ms) : null, !(local && s.health.reachable));
    $('srv-pid').textContent = s.pid ? 'pid ' + s.pid : '';

    var busy = s.phase === 'starting' || s.phase === 'stopping';
    $('restart').disabled = busy;

    // the server died, or never came up: say so and offer a restart
    var down = s.phase === 'failed';
    $('banner').hidden = !down;
    if (down) {
      pill($('banner-pill'), 'crit', 'stopped');
      $('banner-msg').textContent = s.error || 'The server stopped.';
    }
    $('banner-restart').disabled = busy;

    // sidebar
    $('side-local-dot').className = 'dot ' + ph[2];
    $('side-local-r').textContent = ph[1];
    $('side-local').classList.toggle('sel', local);
    $('side-remote').hidden = local;
    $('side-remote').classList.toggle('sel', !local);
    if (!local) {
      $('side-remote-name').textContent = s.target.addr;
      $('side-remote-dot').className = 'dot ' + (s.health.reachable ? (s.target.loopback ? 'ok' : 'wn') : 'bad');
      $('side-remote-r').textContent = s.health.reachable ? (s.target.loopback ? 'connected' : 'no TLS') : 'unreachable';
    }

    // connection pane
    $('conn-kind').textContent = local ? 'local' : 'remote';
    text('conn-addr', s.target.addr ? s.target.addr + (s.target.user ? ' as ' + s.target.user : '') : null, !s.target.addr);
    var reach = s.health.reachable;
    var waiting = local && s.phase !== 'running';
    pill($('conn-state'), reach ? 'good' : waiting ? '' : 'crit',
      reach ? 'yes · ' + ms(s.health.ping_ms) : waiting ? 'waiting for the server' : 'no' + (s.health.error ? ' · ' + s.health.error : ''));
    $('conn-state').title = s.health.error || '';
    text('conn-proto', s.health.protocol ? 'v' + s.health.protocol : null, !s.health.protocol);
    $('use-local').hidden = local;

    // chrome
    var where = local ? 'local' : s.target.addr;
    $('t-crumb').textContent = '— ' + where + (s.target.addr && local ? ' · ' + s.target.addr : '');
    $('t-who').textContent = s.target.user || '';
    $('c-kind').textContent = local ? 'local' : 'remote';
    $('c-addr').textContent = s.target.addr ? '· ' + s.target.addr : '';
    $('s-where').textContent = '◉ ' + (local ? 'local' : 'remote');
    $('s-phase').textContent = local ? 'server ' + ph[1] : (reach ? 'connected' : 'unreachable') + (s.target.loopback ? '' : ' · no TLS');
    $('s-addr').textContent = s.target.addr || '';
    $('s-ping').textContent = reach && s.health.ping_ms != null ? 'ping ' + ms(s.health.ping_ms) : '';
    $('s-version').textContent = s.version ? 'youdahedb-server ' + s.version : '';
  }

  // shown when this page isn't running inside the app (opened in a browser)
  function offline(err) {
    pill($('srv-state'), 'crit', 'no app');
    $('side-local-dot').className = 'dot bad';
    $('side-local-r').textContent = 'no app';
    $('banner').hidden = false;
    pill($('banner-pill'), 'crit', 'not connected');
    $('banner-msg').textContent = err || 'This window runs inside the youdaheDB app. Start it with cargo tauri dev (see app/README.md).';
    $('banner-restart').hidden = true;
    $('restart').disabled = true;
    $('connect').disabled = true;
    $('s-phase').textContent = 'not connected to the app';
    pill($('conn-state'), 'crit', 'no');
  }

  /* ── logs ── */
  var lastSeq = 0, lines = [], tab = 'logs';
  function stamp(t) {
    var d = new Date(t);
    return d.toTimeString().slice(0, 8) + '.' + String(d.getMilliseconds()).padStart(3, '0');
  }
  function lineEl(l) {
    var row = document.createElement('div');
    var ts = document.createElement('span'); ts.className = 'ts'; ts.textContent = stamp(l.ms);
    var lv = document.createElement('span'); lv.className = 'lv ' + l.level; lv.textContent = l.level;
    var src = document.createElement('span'); src.className = 'src'; src.textContent = l.src;
    row.append(ts, ' ', lv, ' ', src, ' ', document.createTextNode(l.msg));
    row.title = l.msg;
    return row;
  }
  function shown(l) { return tab === 'logs' || l.level === 'WARN' || l.level === 'ERROR'; }
  function drawLogs(fresh, added) {
    var box = $('logs');
    var atEnd = box.scrollTop + box.clientHeight >= box.scrollHeight - 4;
    if (fresh) box.textContent = '';
    var add = (fresh ? lines : added || []).filter(shown);
    if (box.querySelector('.empty') && add.length) box.textContent = '';
    add.forEach(function (l) { box.appendChild(lineEl(l)); });
    while (box.children.length > 500) box.removeChild(box.firstChild);
    if (!box.children.length) {
      var e = document.createElement('div'); e.className = 'empty';
      e.textContent = tab === 'logs' ? 'No output yet.' : 'No problems.';
      box.appendChild(e);
    }
    if (atEnd || fresh) box.scrollTop = box.scrollHeight;
    var probs = lines.filter(function (l) { return l.level !== 'INFO'; }).length;
    $('prob-n').textContent = probs ? String(probs) : '';
    $('log-n').textContent = lines.length + (lines.length === 1 ? ' line' : ' lines');
  }
  function setTab(t) {
    tab = t;
    $('pt-logs').classList.toggle('on', t === 'logs');
    $('pt-problems').classList.toggle('on', t === 'problems');
    $('pt-logs').setAttribute('aria-selected', t === 'logs');
    $('pt-problems').setAttribute('aria-selected', t === 'problems');
    drawLogs(true);
  }
  $('pt-logs').onclick = function () { setTab('logs'); };
  $('pt-problems').onclick = function () { setTab('problems'); };

  /* ── poll ── */
  var failures = 0;
  function poll() {
    Promise.all([invoke('status'), invoke('logs', { after: lastSeq })]).then(function (r) {
      failures = 0;
      render(r[0]);
      var fresh = r[1];
      if (fresh.length) {
        lastSeq = fresh[fresh.length - 1].seq;
        lines = lines.concat(fresh).slice(-1000);
        drawLogs(false, fresh);
      }
    }).catch(function (e) {
      if (++failures >= 3) offline('The app stopped answering: ' + e);
    }).then(function () { setTimeout(poll, 1000); });
  }

  /* ── actions ── */
  function restart() {
    $('restart').disabled = true;
    $('banner-restart').disabled = true;
    invoke('restart_server');
  }
  $('restart').onclick = restart;
  $('banner-restart').onclick = restart;

  // loopback by name: the app re-checks what the address resolves to
  function looksLocal(addr) {
    var host = addr.trim().replace(/:\d+$/, '').replace(/^\[|\]$/g, '').toLowerCase();
    return host === '' || host === 'localhost' || host === '::1' || /^127\./.test(host);
  }
  $('f-addr').addEventListener('input', function () {
    $('f-warn').hidden = looksLocal(this.value);
  });
  function result(kind, msg) {
    var el = $('f-result');
    el.hidden = false;
    el.className = 'note ' + kind;
    el.textContent = msg;
  }
  $('connect-form').addEventListener('submit', function (e) {
    e.preventDefault();
    var addr = $('f-addr').value.trim();
    if (!addr) { result('crit', 'Enter an address, like 127.0.0.1:7878.'); $('f-addr').focus(); return; }
    $('connect').disabled = true;
    result('', 'Connecting to ' + addr + '…');
    invoke('connect_remote', { addr: addr, user: $('f-user').value.trim(), password: $('f-pass').value })
      .then(function (c) {
        $('f-pass').value = '';
        result(c.loopback ? 'good' : 'warn',
          'Connected to ' + c.addr + ' · protocol v' + c.protocol + ' · ping ' + ms(c.ping_ms) +
          (c.loopback ? '' : ' · not encrypted'));
      })
      .catch(function (err) { result('crit', 'Couldn’t connect: ' + err); })
      .then(function () { $('connect').disabled = false; });
  });
  $('use-local').onclick = function () {
    invoke('use_local');
    $('f-result').hidden = true;
  };

  // explorer groups fold like the dashboard's
  $('tree').addEventListener('click', function (e) {
    var g = e.target.closest('.grp');
    if (g) { g.classList.toggle('closed'); g.setAttribute('aria-expanded', !g.classList.contains('closed')); }
  });

  if (invoke) poll(); else offline();
})();
