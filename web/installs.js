/* The homepage download counter. Numbers come from /api/installs (our
   database: website downloads live, pip and npm once a day). If they can't be
   read the whole strip goes away; it never shows a made-up number. */
(function () {
  'use strict';
  var box = document.getElementById('installs');
  if (!box) return;
  var KEYS = ['total', 'website', 'pip', 'npm'];
  var still = matchMedia('(prefers-reduced-motion: reduce)');
  var shown = null, target = null, frame = 0;
  var el = {}, bar = {};
  KEYS.forEach(function (k) {
    el[k] = box.querySelector('[data-count="' + k + '"]');
    bar[k] = box.querySelector('[data-bar="' + k + '"]');
  });

  function draw(v) {
    KEYS.forEach(function (k) {
      el[k].textContent = Math.round(v[k]).toLocaleString('en-US');
    });
  }
  function go(next) {
    var from = shown || { total: 0, website: 0, pip: 0, npm: 0 };
    target = next;
    KEYS.forEach(function (k) {
      if (bar[k]) bar[k].style.transform = 'scaleX(' + (next.total ? next[k] / next.total : 0) + ')';
    });
    cancelAnimationFrame(frame);
    if (still.matches) { shown = next; draw(next); return; }
    var start = 0;
    (function step(t) {
      if (t && !start) start = t;
      var p = t ? Math.min(1, (t - start) / 1400) : 0, e = 1 - Math.pow(1 - p, 4);
      var v = {};
      KEYS.forEach(function (k) { v[k] = from[k] + (next[k] - from[k]) * e; });
      shown = v;
      draw(v);
      if (p < 1) frame = requestAnimationFrame(step);
    })(0);
  }
  function load() {
    return fetch('/api/installs').then(function (r) {
      if (!r.ok) throw Error(r.status);
      return r.json();
    }).then(function (d) {
      if (!KEYS.every(function (k) { return Number.isFinite(d[k]); })) throw Error('incomplete');
      box.hidden = false;
      box.classList.add('on');
      if (!target || KEYS.some(function (k) { return d[k] !== target[k]; })) go(d);
    }).catch(function () {
      if (!target) box.hidden = true;
    });
  }
  load();
  setInterval(function () { if (!document.hidden) load(); }, 60000);
})();
