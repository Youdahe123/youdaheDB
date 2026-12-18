/* status.js — the public status page. Reads GET /api/status (same origin;
   the Worker runs the upstream checks and keeps the uptime history) every
   60 s and on Refresh, paused while the tab is hidden. If the call fails it
   keeps what it has, says so, and retries after 60 s, 120 s, ... up to 5 min.
   Loaded in <head>, so the theme is set before paint; the rest waits for the
   DOM. */
(function () {
  'use strict';
  try {
    var saved = localStorage.getItem('ydb-theme');
    var light = saved ? saved === 'light' : matchMedia('(prefers-color-scheme: light)').matches;
    document.documentElement.className = light ? 'light' : '';
  } catch (e) {}

  var EVERY = 60 * 1000, MAX_WAIT = 5 * 60 * 1000;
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
  function p2(n) { return String(n).padStart(2, '0'); }
  function clock(iso) {
    var d = new Date(iso);
    return isNaN(d) ? '—' : p2(d.getHours()) + ':' + p2(d.getMinutes()) + ':' + p2(d.getSeconds());
  }
  var MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  function when(iso) {
    var d = new Date(iso);
    return MONTHS[d.getMonth()] + ' ' + d.getDate() + ', ' + p2(d.getHours()) + ':' + p2(d.getMinutes());
  }
  function longDay(day) { // "2026-12-18" -> "Dec 18, 2026" (a UTC day)
    var x = day.split('-');
    return MONTHS[+x[1] - 1] + ' ' + +x[2] + ', ' + x[0];
  }
  function duration(ms) {
    var m = Math.max(1, Math.round(ms / 60000));
    return m < 60 ? m + ' min' : Math.floor(m / 60) + ' h ' + (m % 60 ? (m % 60) + ' min' : '');
  }
  function pct(v) { return v == null ? '—' : (v === 100 ? '100' : v.toFixed(2)) + '%'; }

  // One bar per day, coloured by the worst status that day; grey for no data.
  function strip(c) {
    var wrap = el('div', 'st-hist');
    var bars = el('div', 'st-days');
    var bad = 0, slow = 0, none = 0;
    (c.days || []).forEach(function (d) {
      var total = d.up + d.degraded + d.down;
      var state = !total ? 'none' : d.down ? 'down' : d.degraded ? 'degraded' : 'up';
      if (state === 'down') bad++;
      else if (state === 'degraded') slow++;
      else if (state === 'none') none++;
      var b = el('i');
      b.dataset.state = state;
      b.title = longDay(d.day) + ' · ' + (total ? pct(Math.round((d.up + d.degraded) / total * 10000) / 100) + ' up' +
        (d.down ? ', ' + d.down + ' failed checks' : d.degraded ? ', ' + d.degraded + ' degraded checks' : '') : 'no data');
      bars.appendChild(b);
    });
    var n = (c.days || []).length;
    bars.setAttribute('role', 'img');
    bars.setAttribute('aria-label', n + ' days: ' + bad + ' with downtime, ' + slow + ' degraded' +
      (none ? ', ' + none + ' without data' : ''));
    wrap.appendChild(bars);
    var axis = el('div', 'st-axis');
    axis.appendChild(el('span', null, n + ' days ago'));
    axis.appendChild(el('span', 'st-up', pct(c.uptime30d) + ' uptime, 30 days'));
    axis.appendChild(el('span', null, 'Today'));
    wrap.appendChild(axis);
    return wrap;
  }

  function boot() {
    theme();
    var $ = function (id) { return document.getElementById(id); };
    var banner = $('st-banner'), rows = $('st-rows'), btn = $('st-refresh'), inc = $('st-incidents');
    var last = null, busy = false, timer = null, fails = 0;

    function setBanner(state, title, sub) {
      banner.dataset.state = state;
      $('st-title').textContent = title;
      $('st-sub').textContent = sub;
    }
    function waiting(list, text) {
      list.textContent = '';
      list.appendChild(el('li', 'st-wait', text));
    }

    function paint(data) {
      var b = BANNER[data.overall] || BANNER.down;
      setBanner(data.overall, b[0], data.stale
        ? 'Live checks are failing, so this is the last good result, from ' + clock(data.checkedAt) + '.'
        : b[1]);
      $('st-stale').hidden = !data.stale;
      $('st-version').textContent = data.version ? 'v' + data.version : 'youdahedb.dev';
      $('st-checked').textContent = 'Last checked ' + clock(data.checkedAt) + (data.stale ? ' (stale)' : '');
      $('st-checked').title = data.checkedAt;
      rows.classList.toggle('stale', !!data.stale);
      rows.textContent = '';
      (data.checks || []).forEach(function (c) {
        var li = el('li', 'st-c');
        li.dataset.state = c.status;
        var line = el('div', 'st-line');
        line.appendChild(el('span', 'name', c.name));
        var s = el('span', 'state');
        s.appendChild(el('i', 'st-sq')).setAttribute('aria-hidden', 'true');
        s.appendChild(el('span', null, WORDS[c.status] || 'Unknown'));
        line.appendChild(s);
        var ms = el('span', 'num', c.latencyMs == null ? '—' : c.latencyMs + ' ms');
        if (c.latencyMs == null) ms.setAttribute('aria-label', 'no latency');
        line.appendChild(ms);
        line.appendChild(el('span', 'detail', c.detail || ''));
        li.appendChild(line);
        if (data.history !== false && c.days && c.days.length) li.appendChild(strip(c));
        rows.appendChild(li);
      });
      inc.textContent = '';
      if (data.history === false) return waiting(inc, 'History isn’t available right now.');
      if (!data.incidents || !data.incidents.length) return waiting(inc, 'No incidents in the last 14 days.');
      data.incidents.forEach(function (i) {
        var li = el('li');
        li.dataset.state = i.status;
        var s = el('span', 'state');
        s.appendChild(el('i', 'st-sq')).setAttribute('aria-hidden', 'true');
        s.appendChild(el('span', null, i.status === 'down' ? 'Down' : 'Degraded'));
        li.appendChild(s);
        li.appendChild(el('span', 'name', i.component));
        var t = when(i.start) + ' – ' + (i.end ? when(i.end) + ' · ' + duration(Date.parse(i.end) - Date.parse(i.start)) : 'ongoing');
        li.appendChild(el('span', 'detail', t));
        inc.appendChild(li);
      });
    }

    // The request failed: keep the last rows, say so, back off.
    function failed(wait) {
      var offline = navigator.onLine === false;
      setBanner('unknown', offline ? 'You’re offline' : 'Couldn’t load live status. Retrying…',
        (offline ? 'Reconnect and it checks again.' : 'Next try in ' + Math.round(wait / 1000) + ' s.') +
        (last ? ' The rows below are from ' + clock(last.checkedAt) + '.' : ''));
      rows.classList.toggle('stale', !!last);
      if (!last) { waiting(rows, 'No results yet.'); waiting(inc, 'No results yet.'); }
    }

    function schedule(ms) {
      clearTimeout(timer);
      timer = setTimeout(tick, ms);
    }
    function load() {
      if (busy) return;
      busy = true;
      btn.disabled = true;
      btn.textContent = 'Checking…';
      var retryAfter = 0;
      fetch('/api/status', { cache: 'no-store', headers: { Accept: 'application/json' } })
        .then(function (r) {
          if (r.status === 429) retryAfter = (+r.headers.get('Retry-After') || 60) * 1000;
          if (!r.ok) throw Error();
          return r.json();
        })
        .then(function (data) {
          if (!data || !data.checks) throw Error();
          last = data;
          fails = 0;
          paint(data);
          schedule(EVERY);
        })
        .catch(function () {
          fails++;
          var wait = Math.max(retryAfter, Math.min(MAX_WAIT, EVERY * Math.pow(2, fails - 1)));
          failed(wait);
          schedule(wait);
        })
        .then(function () {
          busy = false;
          btn.disabled = false;
          btn.textContent = 'Refresh';
        });
    }
    // Paused while the tab is hidden; checks again when it comes back.
    function tick() {
      if (document.visibilityState === 'visible') load();
      else { timer = null; $('st-auto').textContent = 'Auto-refresh paused'; }
    }
    document.addEventListener('visibilitychange', function () {
      if (document.visibilityState !== 'visible') {
        $('st-auto').textContent = 'Auto-refresh paused';
        return;
      }
      $('st-auto').textContent = 'Auto-refresh every 60 s';
      if (!timer || !last || Date.now() - Date.parse(last.checkedAt) > EVERY) load();
    });
    addEventListener('online', load);
    btn.addEventListener('click', load);
    load();
  }

  if (document.readyState === 'loading') addEventListener('DOMContentLoaded', boot);
  else boot();
})();
