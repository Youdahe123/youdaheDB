// Records the single youdaheDB demo film (film.html) with the installed Chrome.
// The film drives the real home page in an iframe, so both are served from the
// repo root on one origin. Output: out/youdahedb-demo.webm
const { chromium } = require('playwright-core');
const { spawn } = require('child_process');
const path = require('path');
const fs = require('fs');

const ROOT = path.resolve(__dirname, '..', '..');
const OUT = path.join(__dirname, 'out');
const PORT = 8766;
fs.mkdirSync(OUT, { recursive: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

(async () => {
  const server = spawn('python3', ['-m', 'http.server', String(PORT), '--bind', '127.0.0.1'], { cwd: ROOT, stdio: 'ignore' });
  await sleep(800);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    const ctx = await browser.newContext({
      viewport: { width: 1280, height: 720 }, deviceScaleFactor: 1, colorScheme: 'dark',
      recordVideo: { dir: OUT, size: { width: 1280, height: 720 } },
    });
    await ctx.addInitScript(() => { try { localStorage.setItem('ydb-theme', 'dark'); localStorage.setItem('ydb-ann', 'off'); } catch (e) {} });
    const page = await ctx.newPage();
    await page.goto(`http://127.0.0.1:${PORT}/tools/site-video/film.html`);
    await page.waitForFunction(() => document.title === 'done', null, { timeout: 180000, polling: 500 });
    await sleep(400);
    const video = page.video();
    await ctx.close();
    const dest = path.join(OUT, 'youdahedb-demo.webm');
    fs.renameSync(await video.path(), dest);
    console.log(dest, (fs.statSync(dest).size / 1024 / 1024).toFixed(1) + ' MB');
  } finally {
    await browser.close();
    server.kill();
  }
})();
