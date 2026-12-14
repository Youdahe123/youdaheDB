// The five levels (memtable, L0, L1, L2, L3) and the traversal graph behind
// them: one module, used by the first-launch screen and by Get Started's
// replay, so both run the same animation.
//
//   var c = YCine.create({ stage, canvas, layers, onHit })
//   c.measure()           read where the levels sit (no transforms applied)
//   c.pose(mode, ms)      move the levels: 'open' (their place), 'reveal'
//                         (centred in the window), 'closed' (collapsed into
//                         a stack, centred), 'center' (open, centred),
//                         'zoom' (closed, scaled through and faded)
//   c.play() / c.pause()  the graph loop; it also stops while the window is
//                         hidden
//   c.surge()             every memtable node fires at once, fast; returns ms
//   c.still()             one frame, no motion (reduced motion)
//
// The graph is a drawing, not data: nodes sit in each level's band, edges
// run from each node to two nodes in the level below, and pulses walk them
// top to bottom the way a lookup checks memtable, then L0 down to L3.
(function () {
  'use strict';
  var COUNTS = [4, 7, 9, 12, 15];      // nodes per level, 47 in all
  var SEGS = [1, 4, 3, 6, 10];         // table outlines drawn in each plate
  var AMBIENT = 56;                    // faint nodes around the levels, no pulses
  var MAXW = 4;                        // pulses at once, between surges

  // a small seeded generator, so the graph is the same on every launch
  function rng(seed) {
    return function () {
      seed |= 0; seed = seed + 0x6D2B79F5 | 0;
      var t = Math.imul(seed ^ seed >>> 15, 1 | seed);
      t = t + Math.imul(t ^ t >>> 7, 61 | t) ^ t;
      return ((t ^ t >>> 14) >>> 0) / 4294967296;
    };
  }
  function ease(t) { return t < .5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2; }

  function create(o) {
    var stage = o.stage, cv = o.canvas, layers = [].slice.call(o.layers);
    var ctx = cv.getContext('2d');
    var css = getComputedStyle(document.documentElement);
    var BLUE = css.getPropertyValue('--blue').trim() || '#3987e5';
    var LINE = css.getPropertyValue('--line').trim();
    var T4 = css.getPropertyValue('--t4').trim();
    var T3 = css.getPropertyValue('--t3').trim();
    var T0 = css.getPropertyValue('--t0').trim();
    var bands = [], nodes = [], edges = [], down = [], amb = [];
    var W = 0, H = 0, dpr = 1, base = null;
    var walkers = [], flashes = [], raf = 0, last = 0, nextSpawn = 0, running = false, mode = 'open';

    layers.forEach(function (li, i) {
      var p = li.querySelector('.ly-p');
      for (var k = 0; k < SEGS[i]; k++) p.append(document.createElement('i'));
    });

    /* ── geometry ── */
    function measure() {
      var keep = [stage.style.transform, stage.style.transition];
      var kept = layers.map(function (li) { return [li.style.transform, li.style.transition]; });
      stage.style.transition = 'none'; stage.style.transform = 'none';
      layers.forEach(function (li) { li.style.transition = 'none'; li.style.transform = 'none'; });
      var r0 = stage.getBoundingClientRect();
      bands = layers.map(function (li) {
        var b = li.querySelector('.ly-p').getBoundingClientRect();
        return { x0: b.left - r0.left, x1: b.right - r0.left, y: b.top - r0.top + b.height / 2, h: b.height };
      });
      var tr = layers[0].querySelector('.ly-b').parentNode.getBoundingClientRect();
      stage._cx = r0.left + (tr.left - r0.left) + tr.width / 2;   // the plates' centre line, in the window
      stage._r = r0;
      stage.style.transform = keep[0];
      layers.forEach(function (li, i) { li.style.transform = kept[i][0]; });
      void stage.offsetWidth;
      stage.style.transition = keep[1];
      layers.forEach(function (li, i) { li.style.transition = kept[i][1]; });
      build(r0.width, r0.height);
    }

    function build(w, h) {
      W = w; H = h;
      dpr = Math.min(2, window.devicePixelRatio || 1);
      cv.width = Math.round(w * dpr); cv.height = Math.round(h * dpr);
      var rand = rng(7);
      nodes = []; edges = []; down = [];
      bands.forEach(function (b, li) {
        var n = COUNTS[li], span = b.x1 - b.x0;
        for (var j = 0; j < n; j++) {
          var x = b.x0 + (j + .5) / n * span + (rand() - .5) * span / n * .6;
          nodes.push({ x: x, y: b.y + (rand() - .5) * b.h * .7, l: li, hit: -1e9 });
          down.push([]);
        }
      });
      // the field around them: faint nodes, each tied to its two nearest
      var core = nodes.length;
      // one node per cell of a loose grid, so the field is even; none on the levels
      var C = 9, R = 10;
      for (var gy = 0; gy < R; gy++) for (var gx = 0; gx < C; gx++) {
        if (nodes.length - core >= AMBIENT) break;
        var x = (gx + .2 + rand() * .6) * w / C, y = (gy + .2 + rand() * .6) * h / R;
        var near = bands.some(function (b) { return y > b.y - 30 && y < b.y + 30 && x > b.x0 - 150 && x < b.x1 + 100; });
        if (near || (y > bands[0].y - 20 && y < bands[4].y + 20 && x > bands[4].x0 - 20 && x < bands[4].x1 + 20)) continue;
        nodes.push({ x: x, y: y, l: -1, hit: -1e9 }); down.push([]);
      }
      amb = [];
      for (var i = core; i < nodes.length; i++) {
        var a = nodes[i], by = [];
        nodes.forEach(function (b, j) { if (j !== i) by.push([Math.hypot(b.x - a.x, b.y - a.y), j]); });
        by.sort(function (p, q) { return p[0] - q[0]; });
        by.slice(0, 3).forEach(function (d) { if (d[0] < 125) amb.push([i, d[1]]); });
      }
      nodes.forEach(function (a, i) {
        if (a.l < 0 || a.l === 4) return;
        var below = [];
        nodes.forEach(function (b, k) { if (b.l === a.l + 1) below.push(k); });
        below.sort(function (p, q) { return Math.abs(nodes[p].x - a.x) - Math.abs(nodes[q].x - a.x); });
        var pick = below.slice(0, 3);
        pick.splice(Math.floor(rand() * 3), 1);          // two of the three nearest
        pick.forEach(function (k) { edges.push([i, k]); down[i].push(k); });
      });
      // the still part, drawn once: edges, then nodes
      base = document.createElement('canvas');
      base.width = cv.width; base.height = cv.height;
      var g = base.getContext('2d');
      g.scale(dpr, dpr);
      g.lineWidth = 1;
      // the field fades out away from the levels
      var mx = (bands[4].x0 + bands[4].x1) / 2, my = (bands[0].y + bands[4].y) / 2, far = Math.hypot(w, h) / 2;
      var fade = function (n) { return Math.max(.15, 1 - Math.hypot(n.x - mx, n.y - my) / far); };
      g.strokeStyle = LINE;
      amb.forEach(function (e) {
        var a = nodes[e[0]], b = nodes[e[1]];
        g.globalAlpha = .7 * Math.min(fade(a), fade(b));
        g.beginPath(); g.moveTo(a.x, a.y); g.lineTo(b.x, b.y); g.stroke();
      });
      g.globalAlpha = 1;
      g.strokeStyle = LINE;
      g.beginPath();
      edges.forEach(function (e) { var a = nodes[e[0]], b = nodes[e[1]]; g.moveTo(a.x, a.y); g.lineTo(b.x, b.y); });
      g.stroke();
      nodes.forEach(function (n) {
        g.fillStyle = n.l < 0 ? T4 : T3;
        g.globalAlpha = n.l < 0 ? fade(n) : 1;
        g.fillRect(Math.round(n.x) - 1, Math.round(n.y) - 1, 2, 2);
      });
      g.globalAlpha = 1;
      walkers = []; flashes = [];
      if (!running) still();
    }

    /* ── poses: where the levels sit ── */
    function pose(m, ms, curve) {
      mode = m;
      var r = stage._r || stage.getBoundingClientRect();
      var dx = Math.round(window.innerWidth / 2 - (stage._cx || r.left + r.width / 2));
      var mid = bands.reduce(function (s, b) { return s + b.y; }, 0) / (bands.length || 1);
      var tr = ms ? 'transform ' + ms + 'ms ' + (curve || 'cubic-bezier(.76,0,.24,1)') : 'none';
      stage.style.transition = ms ? tr + ', opacity ' + ms + 'ms' : 'none';
      layers.forEach(function (li) { li.style.transition = tr; });
      stage.className = stage.className.replace(/\bm-\w+/g, '').trim() + ' m-' + m;
      stage.style.transform = m === 'open' ? '' : m === 'zoom' ? 'translateX(' + dx + 'px) scale(2.6)' : 'translateX(' + dx + 'px)';
      layers.forEach(function (li, i) {
        var stack = m === 'closed' || m === 'zoom';
        li.style.transform = stack && bands[i] ? 'translateY(' + Math.round(mid - bands[i].y + (i - 2) * Math.round(bands[i].h * .75)) + 'px) scaleY(.65)' : '';
      });
      if (!ms) void stage.offsetWidth;
    }

    /* ── the loop ── */
    function spawn(now, speed, from) {
      var tops = [];
      nodes.forEach(function (n, i) { if (n.l === 0) tops.push(i); });
      var path = [from != null ? from : tops[Math.floor(Math.random() * tops.length)]];
      while (down[path[path.length - 1]].length) {
        var d = down[path[path.length - 1]];
        path.push(d[Math.floor(Math.random() * d.length)]);
      }
      walkers.push({ path: path, t0: now, sp: speed, seg: -1 });
    }
    function hit(i, now) {
      nodes[i].hit = now;
      flashes.push({ n: i, t0: now });
      if (o.onHit) o.onHit(nodes[i].l);
    }
    function frame(now) {
      raf = requestAnimationFrame(frame);
      if (now - last > 250) nextSpawn = Math.max(nextSpawn, now);   // back from a pause: no burst
      last = now;
      if (now >= nextSpawn && walkers.length < MAXW) {
        spawn(now, 300 + Math.random() * 120);
        nextSpawn = now + 650 + Math.random() * 450;
      }
      draw(now);
    }
    function draw(now) {
      ctx.setTransform(1, 0, 0, 1, 0, 0);
      ctx.clearRect(0, 0, cv.width, cv.height);
      if (!base) return;
      ctx.drawImage(base, 0, 0);
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.strokeStyle = BLUE; ctx.fillStyle = BLUE; ctx.lineWidth = 1;
      walkers = walkers.filter(function (w) {
        var p = (now - w.t0) / w.sp, seg = Math.floor(p), last = w.path.length - 1;
        if (p < 0) return true;       // a surge pulse that hasn't left yet
        while (w.seg < Math.min(seg, last)) { w.seg++; hit(w.path[w.seg], now); }
        // the trail: segments walked so far, fading behind the head
        for (var s = 0; s < Math.min(seg, last); s++) {
          var age = p - (s + 1);
          var a = Math.max(0, .55 - age * .28);
          if (!a) continue;
          var A = nodes[w.path[s]], B = nodes[w.path[s + 1]];
          ctx.globalAlpha = a;
          ctx.beginPath(); ctx.moveTo(A.x, A.y); ctx.lineTo(B.x, B.y); ctx.stroke();
        }
        if (seg < last) {
          var f = ease(p - seg), A2 = nodes[w.path[seg]], B2 = nodes[w.path[seg + 1]];
          var t1 = Math.max(0, f - .3);
          var hx = A2.x + (B2.x - A2.x) * f, hy = A2.y + (B2.y - A2.y) * f;
          ctx.globalAlpha = .9;
          ctx.beginPath(); ctx.moveTo(A2.x + (B2.x - A2.x) * t1, A2.y + (B2.y - A2.y) * t1); ctx.lineTo(hx, hy); ctx.stroke();
          ctx.fillRect(Math.round(hx) - 1.5, Math.round(hy) - 1.5, 3, 3);
        }
        return p < last + 2;     // kept until its trail has faded
      });
      // a node that's hit: a square ring opening out, the node itself white
      flashes = flashes.filter(function (fl) {
        var k = (now - fl.t0) / 520;
        if (k >= 1) return false;
        var n = nodes[fl.n], r = 2 + k * 9;
        ctx.globalAlpha = .7 * (1 - k);
        ctx.strokeRect(Math.round(n.x - r) + .5, Math.round(n.y - r) + .5, Math.round(r * 2), Math.round(r * 2));
        if (k < .4) { ctx.fillStyle = T0; ctx.globalAlpha = 1 - k / .4; ctx.fillRect(Math.round(n.x) - 1.5, Math.round(n.y) - 1.5, 3, 3); ctx.fillStyle = BLUE; }
        return true;
      });
      ctx.globalAlpha = 1;
    }

    function play() {
      if (running) return;
      running = true;
      if (!document.hidden) { last = performance.now(); raf = requestAnimationFrame(frame); }
    }
    function pause() { running = false; cancelAnimationFrame(raf); raf = 0; }
    document.addEventListener('visibilitychange', function () {
      if (!running) return;
      if (document.hidden) { cancelAnimationFrame(raf); raf = 0; }
      else if (!raf) { last = performance.now(); raf = requestAnimationFrame(frame); }
    });

    function surge() {
      var now = performance.now(), sp = 170;
      walkers = [];
      nodes.forEach(function (n, i) {
        if (n.l === 0) for (var k = 0; k < 3; k++) spawn(now + k * 70, sp, i);
      });
      nextSpawn = now + 4 * sp + 900;
      return 4 * sp + 210 + 400;     // until the last pulse reaches L3, plus its flash
    }
    // reduced motion: one frame, one lookup drawn as a still line through all five
    function still() {
      draw(0);
      if (!nodes.length) return;
      var i = 0; while (nodes[i].l !== 0) i++;
      i += 1;
      var path = [i];
      while (down[path[path.length - 1]].length) path.push(down[path[path.length - 1]][0]);
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.strokeStyle = BLUE; ctx.fillStyle = BLUE; ctx.globalAlpha = .5;
      ctx.beginPath();
      path.forEach(function (k, j) { var n = nodes[k]; if (j) ctx.lineTo(n.x, n.y); else ctx.moveTo(n.x, n.y); });
      ctx.stroke();
      ctx.globalAlpha = .9;
      path.forEach(function (k) { var n = nodes[k]; ctx.fillRect(Math.round(n.x) - 1.5, Math.round(n.y) - 1.5, 3, 3); });
      ctx.globalAlpha = 1;
    }

    return { measure: measure, pose: pose, play: play, pause: pause, surge: surge, still: still,
      mode: function () { return mode; } };
  }

  window.YCine = { create: create };
})();
