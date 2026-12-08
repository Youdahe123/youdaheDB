// Records a walkthrough of web/dashboard.html: network map, the agent tuning
// the database, a query and its trace, and a leader failover.
// Output: out/youdahedb-console.webm. Run from this folder after the setup in
// README.md (playwright-core + its ffmpeg).
const { chromium } = require('playwright-core');
const { spawn } = require('child_process');
const path = require('path');
const fs = require('fs');

const WEB = path.resolve(__dirname, '..', '..', 'web');
const OUT = path.join(__dirname, 'out');
const PORT = 8767;
fs.mkdirSync(OUT, { recursive: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// headless video has no cursor: draw one that follows the mouse
const CURSOR = () => {
  addEventListener('DOMContentLoaded', () => {
    const c = document.createElement('div');
    c.style.cssText = 'position:fixed;z-index:99999;left:0;top:0;width:18px;height:18px;pointer-events:none;transition:transform .05s linear';
    c.innerHTML = '<svg width="18" height="18" viewBox="0 0 18 18"><path d="M2 1l12 7-5.5 1.2L6 15z" fill="#fff" stroke="#000" stroke-width="1"/></svg>';
    document.body.appendChild(c);
    addEventListener('mousemove', (e) => { c.style.transform = `translate(${e.clientX - 2}px,${e.clientY - 1}px)`; }, true);
    addEventListener('mousedown', () => { c.firstChild.style.transform = 'scale(.85)'; }, true);
    addEventListener('mouseup', () => { c.firstChild.style.transform = ''; }, true);
  });
};

(async () => {
  const server = spawn('python3', ['-m', 'http.server', String(PORT), '--bind', '127.0.0.1'], { cwd: WEB, stdio: 'ignore' });
  await sleep(800);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const ctx = await browser.newContext({
      viewport: { width: 1440, height: 860 }, deviceScaleFactor: 1, colorScheme: 'dark',
      recordVideo: { dir: OUT, size: { width: 1440, height: 860 } },
    });
    await ctx.addInitScript(CURSOR);
    const page = await ctx.newPage();
    const m = page.mouse;
    // glide to the middle of an element, then click it
    const go = async (sel, click = true, steps = 25) => {
      const box = await page.locator(sel).first().boundingBox();
      await m.move(box.x + box.width / 2, box.y + box.height / 2, { steps });
      if (click) { await sleep(150); await m.down(); await sleep(70); await m.up(); }
    };
    await page.goto(`http://127.0.0.1:${PORT}/dashboard.html`);
    await m.move(720, 430);
    await sleep(3500);

    // network map: hover the slowest flow, switch the overlay
    await go('#map .edge >> nth=4', false, 30); await sleep(1600);
    await go('.chip[data-m="tput"]'); await sleep(1800);
    await go('.chip[data-m="p99"]'); await sleep(800);

    // the agent: describe the app, apply what it proposes
    await go('#ask');
    await page.keyboard.type("We're building a multiplayer game. Lots of small writes.", { delay: 32 });
    await sleep(300); await page.keyboard.press('Enter');
    await sleep(2600);
    await go('.prop:not(.done) [data-a]'); await sleep(2400);
    await go('.prop:not(.done) [data-a]'); await sleep(4200);

    // a query and its trace
    await go('.it[data-q="2"]'); await sleep(3200);
    await go('.tab[data-view="traces"]'); await sleep(1200);
    await go('#tlist tr >> nth=1'); await sleep(2400);
    await go('.tab[data-view="tuning"]'); await sleep(2400);

    // failover: take the leader down, watch the election, bring it back
    await go('.tab[data-view="network"]'); await sleep(800);
    await go('#map .node[data-id="n2"]'); await sleep(900);
    await go('#b-fail'); await sleep(5200);
    await go('#b-heal'); await sleep(2500);

    const video = page.video();
    await ctx.close();
    const dest = path.join(OUT, 'youdahedb-console.webm');
    fs.renameSync(await video.path(), dest);
    console.log(dest, (fs.statSync(dest).size / 1024 / 1024).toFixed(1) + ' MB');
  } finally {
    await browser.close();
    server.kill();
  }
})();
