// Records the hero animation and the product walkthrough with system Chrome.
const { chromium } = require('playwright-core');
const path = require('path');
const fs = require('fs');
const OUT = path.join(__dirname, 'out');
fs.mkdirSync(OUT, { recursive: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function recordHero(browser) {
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 }, deviceScaleFactor: 1,
    recordVideo: { dir: OUT, size: { width: 1280, height: 720 } } });
  const page = await ctx.newPage();
  await page.goto('file://' + path.join(__dirname, 'hero.html'));
  await sleep(10000);
  const v = page.video();
  await ctx.close();
  fs.renameSync(await v.path(), path.join(OUT, 'hero.webm'));
}

// ── walkthrough: injected cursor, zoom and captions over the real site ──
const OVERLAY = `
(() => {
  const s = document.createElement('style');
  s.textContent = \`
    html{scroll-behavior:auto!important}
    body{transition:transform .9s cubic-bezier(.65,0,.35,1)}
    .topnav{transition:opacity .3s}
    #rc-cur{position:fixed;left:0;top:0;width:22px;height:22px;z-index:99999;pointer-events:none;
      transition:transform .8s cubic-bezier(.65,0,.35,1)}
    #rc-cur svg{filter:drop-shadow(0 2px 4px rgba(0,0,0,.4))}
    #rc-ring{position:fixed;width:36px;height:36px;margin:-18px 0 0 -18px;border:2px solid #3987e5;border-radius:50%;
      z-index:99998;pointer-events:none;opacity:0}
    #rc-ring.go{animation:rc .5s ease-out}
    @keyframes rc{from{opacity:.9;transform:scale(.4)}to{opacity:0;transform:scale(1.6)}}
    #rc-cap{position:fixed;left:50%;bottom:34px;transform:translateX(-50%);z-index:99999;background:rgba(0,0,0,.86);color:#fff;
      font:500 19px Geist,-apple-system,sans-serif;padding:12px 20px;letter-spacing:-.01em;max-width:900px;text-align:center;
      transition:opacity .35s;opacity:0;pointer-events:none;border:1px solid rgba(255,255,255,.15)}
    #rc-cap small{display:inline-block;font:500 11px 'Geist Mono',monospace;letter-spacing:.12em;padding:2px 7px;margin-right:10px;border:1px solid;vertical-align:2px}
    .announce,.ann,[class*=announce]{display:none!important}
  \`;
  document.head.appendChild(s);
  const c = document.createElement('div'); c.id = 'rc-cur';
  c.innerHTML = '<svg width="22" height="22" viewBox="0 0 24 24"><path d="M4 2l16 10-7 1.5L9.5 21z" fill="#fff" stroke="#000" stroke-width="1.5" stroke-linejoin="round"/></svg>';
  const r = document.createElement('div'); r.id = 'rc-ring';
  const cap = document.createElement('div'); cap.id = 'rc-cap';
  document.body.after(c, r, cap);
  window.rc = {
    move(x, y) { c.style.transform = 'translate(' + x + 'px,' + y + 'px)'; this.x = x; this.y = y; },
    ring() { r.style.left = this.x + 'px'; r.style.top = this.y + 'px'; r.classList.remove('go'); void r.offsetWidth; r.classList.add('go'); },
    cap(html) { cap.style.opacity = 0; setTimeout(() => { cap.innerHTML = html; cap.style.opacity = html ? 1 : 0; }, 250); },
    zoom(scale, cx, cy) {
      const b = document.body, nav = document.querySelector('.topnav');
      if (scale === 1) { b.style.transform = ''; if (nav) setTimeout(() => nav.style.opacity = '', 700); return; }
      if (nav) nav.style.opacity = 0;
      b.style.transition = 'none';
      b.style.transformOrigin = cx + 'px ' + (scrollY + cy) + 'px';
      void b.offsetWidth;
      b.style.transition = '';
      b.style.transform = 'scale(' + scale + ')';
    },
    scrollTo(y, ms) {
      return new Promise((res) => {
        const y0 = scrollY, t0 = performance.now();
        const step = (t) => { const k = Math.min(1, (t - t0) / ms), e = k < .5 ? 4 * k * k * k : 1 - Math.pow(-2 * k + 2, 3) / 2;
          scrollTo(0, y0 + (y - y0) * e); k < 1 ? requestAnimationFrame(step) : res(); };
        requestAnimationFrame(step);
      });
    }
  };
  window.rc.move(640, 400);
})();`;

const TAG = { live: '<small style="color:#0ca30c">LIVE</small>', next: '<small style="color:#3987e5">COMING NEXT</small>' };

async function recordDemo(browser) {
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 }, deviceScaleFactor: 1, colorScheme: 'dark',
    recordVideo: { dir: OUT, size: { width: 1280, height: 720 } } });
  await ctx.addInitScript(() => { try { localStorage.setItem('ydb-theme', 'dark'); localStorage.setItem('ydb-ann', 'off'); } catch (e) {} });
  const page = await ctx.newPage();
  await page.goto('http://localhost:8765/home.html');
  await page.waitForLoadState('networkidle');
  await page.evaluate(OVERLAY);
  const ev = (js) => page.evaluate(js);
  const top = (sel) => page.evaluate((s) => document.querySelector(s).getBoundingClientRect().top + scrollY, sel);
  const center = async (sel) => page.evaluate((s) => { const r = document.querySelector(s).getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }, sel);
  async function point(sel, click) {
    const [x, y] = await center(sel); await ev(`rc.move(${x},${y})`); await sleep(850);
    if (click) { await ev('rc.ring()'); await page.click(sel); await sleep(300); }
  }
  const scrollTo = async (sel, off = 70, ms = 1400) => { const y = await top(sel); await ev(`rc.scrollTo(${y - off},${ms})`); await sleep(200); };

  // 1. hero
  await sleep(600);
  await ev(`rc.cap('youdaheDB: every write saved, every read in microseconds')`);
  await point('.hero h1'); await sleep(1600);
  await point('.proof .pf:nth-child(2)');
  await ev(`rc.cap('${TAG.live}0 acknowledged writes lost across 25 kill -9 crash runs')`); await sleep(2400);

  // 2. why different
  await scrollTo('main .grid.g3.feat', 260);
  await ev(`rc.cap('Durable and fast, without picking one')`); await sleep(2200);

  // 3. walkthrough
  await scrollTo('#lab', 30);
  await ev(`rc.cap('${TAG.live}Write a key: appended to the log and fsynced before OK')`);
  await point('[data-lab=write]', true);
  const lab = await center('.lab-run');
  await ev(`rc.zoom(1.45, ${lab[0]}, ${lab[1] - 80})`); await sleep(2600);
  await ev('rc.zoom(1)'); await sleep(900);
  await ev(`rc.cap('Fill memory: the memtable flushes to an immutable file, committed in the manifest')`);
  await point('[data-lab=fill]', true);
  const grid = await center('.lab-grid');
  await ev(`rc.zoom(1.35, ${grid[0]}, ${grid[1]})`); await sleep(3000);
  await ev('rc.zoom(1)'); await sleep(900);
  await ev(`rc.cap('A missing key: bloom filters rule out every file, 0 disk reads')`);
  await point('[data-lab=miss]', true);
  await ev(`rc.zoom(1.45, ${lab[0]}, ${lab[1] - 60})`); await sleep(3200);
  await ev('rc.zoom(1)'); await sleep(900);

  // 4. under the hood
  await scrollTo('.hood', 120, 1600);
  await ev(`rc.cap('Eight pieces, each with one job: Live, Next release, Building next')`);
  await point('.hood > div:nth-child(1) h3'); await sleep(1400);
  await point('.hood > div:nth-child(6) h3'); await sleep(1600);

  // 5. measured
  await scrollTo('.bench', 160, 1400);
  await ev(`rc.cap('${TAG.live}Measured: 10,533 / 10,533 writes recovered · 8,212 / 8,212 corruptions caught')`);
  await point('.bench .bc:nth-child(2)'); await sleep(2200);

  // 6. AI + MCP + TCP/auth (coming next)
  await scrollTo('.uses', 170, 1600);
  await ev(`rc.cap('${TAG.next}MCP server: agents get get / put / scan / search tools over durable memory')`);
  await point('.uses .cell:nth-child(1) h3');
  const mcp = await center('.uses .cell:nth-child(1)');
  await ev(`rc.zoom(1.4, ${mcp[0]}, ${mcp[1]})`); await sleep(3000);
  await ev('rc.zoom(1)'); await sleep(900);
  await scrollTo('.split .code', 140, 1200);
  await ev(`rc.cap('${TAG.next}Point any MCP client at youdaheDB  ·  ${TAG.live.replace('LIVE','LIVE')}embed it in your app today')`);
  await point('.split .code:nth-child(1) pre'); await sleep(1800);
  await point('.split .code:nth-child(2) pre'); await sleep(1800);

  // 7. search demo
  await scrollTo('#vq', 200, 1400);
  await ev(`rc.cap('How AI search ranks passages by similarity')`);
  await point('.vchip[data-q="skip files without reading the disk"]', true); await sleep(2200);

  // 8. roadmap
  await scrollTo('.road', 180, 1400);
  await ev(`rc.cap('${TAG.next}Building next: MCP server, batched reads, TCP server with auth')`);
  await point('.road > div:nth-child(3)'); await sleep(2600);
  await ev(`rc.cap('youdaheDB · start building today')`); await sleep(1800);
  await ev(`rc.cap('')`); await sleep(500);

  const v = page.video();
  await ctx.close();
  fs.renameSync(await v.path(), path.join(OUT, 'demo.webm'));
}

(async () => {
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  const which = process.argv[2] || 'both';
  if (which !== 'demo') await recordHero(browser);
  if (which !== 'hero') await recordDemo(browser);
  await browser.close();
  for (const f of fs.readdirSync(OUT)) console.log(f, (fs.statSync(path.join(OUT, f)).size / 1024).toFixed(0) + ' KB');
})();
