/* status.js — the public status page. Reads GET /api/status (same origin;
   the Worker runs the upstream checks) every 60 s and on Refresh. Loaded in
   <head>, so the theme is set before paint; the rest waits for the DOM. */
(function () {
  'use strict';
  try {
    var saved = localStorage.getItem('ydb-theme');
    var light = saved ? saved === 'light' : matchMedia('(prefers-color-scheme: light)').matches;
    document.documentElement.className = light ? 'light' : '';
  } catch (e) {}

  var EVERY = 60 * 1000;
  var WORDS = { up: 'Operational', degraded: 'Degraded', down: 'Down' };
  var BANNER = {
    up: ['All systems operational', 'Every check passed.'],
    degraded: ['Some systems degraded', 'Something is slow or behind. Details below.'],
    down: ['Outage', 'At least one service is down. Details below.']
  };

  function theme() {
    var btn = document.getElementById('theme-toggle');
    if (!btn) return;
    var isLight = document.documentElement.classList.contains('light');
    function apply(on) {
      isLight = on;
      document.documentElement.classList.toggle('light', on);
      document.body.classList.toggle('light', on);
      btn.textContent = on ? 'Dark' : 'Light';
      btn.setAttribute('aria-pressed', String(on));
    }
    apply(isLight);
    btn.addEventListener('click', function () {
      apply(!isLight);
      try { localStorage.setItem('ydb-theme', isLight ? 'light' : 'dark'); } catch (e) {}
    });
  }

  function el(tag, cls, text) {
    var n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text != null) n.textContent = text;
    return n;
  }
  function clock(iso) {
    var d = new Date(iso);
    if (isNaN(d)) return '—';
    function p(n) { return String(n).padStart(2, '0'); }
    return p(d.getHours()) + ':' + p(d.getMinutes()) + ':' + p(d.getSeconds());
  }

  function boot() {
    theme();
    var $ = function (id) { return document.getElementById(id); };
    var banner = $('st-banner'), rows = $('st-rows'), btn = $('st-refresh');
    var last = null, busy = false, timer = null;

    function setBanner(state, title, sub) {
      banner.dataset.state = state;
      $('st-title').textContent = title;
      $('st-sub').textContent = sub;
    }

    function paint(data) {
      var b = BANNER[data.overall] || BANNER.down;
      setBanner(data.overall, b[0], b[1]);
      $('st-version').textContent = data.version ? 'v' + data.version : 'youdahedb.dev';
      $('st-checked').textContent = 'Last checked ' + clock(data.checkedAt);
      $('st-checked').title = data.checkedAt;
      rows.textContent = '';
      (data.checks || []).forEach(function (c) {
        var tr = el('tr');
        tr.dataset.state = c.status;
        tr.appendChild(el('th', 'name', c.name)).scope = 'row';
        var s = el('td', 'state');
        s.appendChild(el('i', 'st-sq')).setAttribute('aria-hidden', 'true');
        s.appendChild(el('span', null, WORDS[c.status] || 'Unknown'));
        tr.appendChild(s);
        var ms = el('td', 'num', c.latencyMs == null ? '—' : c.latencyMs + ' ms');
        if (c.latencyMs == null) ms.setAttribute('aria-label', 'no latency');
        tr.appendChild(ms);
        tr.appendChild(el('td', 'detail', c.detail || ''));
        rows.appendChild(tr);
      });
    }

    // The request itself failed: keep the last rows, marked stale.
    function failed() {
      var offline = navigator.onLine === false;
      setBanner('unknown', offline ? 'You’re offline' : 'Can’t reach the status service',
        (offline ? 'Reconnect to check again.' : 'Try Refresh in a moment.') +
        (last ? ' The rows below are from ' + clock(last.checkedAt) + '.' : ''));
      rows.classList.toggle('stale', !!last);
      if (!last) {
        rows.textContent = '';
        var tr = el('tr', 'st-wait'), td = el('td', null, 'No results yet.');
        td.colSpan = 4;
        tr.appendChild(td);
        rows.appendChild(tr);
      }
    }

    function load() {
      if (busy) return;
      busy = true;
      btn.disabled = true;
      btn.textContent = 'Checking…';
      fetch('/api/status', { cache: 'no-store', headers: { Accept: 'application/json' } })
        .then(function (r) { if (!r.ok) throw Error(); return r.json(); })
        .then(function (data) {
          if (!data || !data.checks) throw Error();
          last = data;
          rows.classList.remove('stale');
          paint(data);
        })
        .catch(failed)
        .then(function () {
          busy = false;
          btn.disabled = false;
          btn.textContent = 'Refresh';
          clearTimeout(timer);
          timer = setTimeout(tick, EVERY);
        });
    }
    // Paused while the tab is hidden; checks again when it comes back.
    function tick() {
      if (document.visibilityState === 'visible') load();
      else $('st-auto').textContent = 'Auto-refresh paused';
    }
    document.addEventListener('visibilitychange', function () {
      if (document.visibilityState !== 'visible') return;
      $('st-auto').textContent = 'Auto-refresh every 60 s';
      if (!last || Date.now() - Date.parse(last.checkedAt) > EVERY) load();
    });
    addEventListener('online', load);
    btn.addEventListener('click', load);
    load();
  }

  if (document.readyState === 'loading') addEventListener('DOMContentLoaded', boot);
  else boot();
})();
