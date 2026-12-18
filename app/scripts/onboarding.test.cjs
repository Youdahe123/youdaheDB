// First-launch Tutorial, the update banner and Send feedback: wiring checks
// (the window's scripts need a DOM, so these read the sources).
const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const ui = name => readFileSync(join(__dirname, '../ui', name), 'utf8');
const rs = name => readFileSync(join(__dirname, '../src-tauri/src', name), 'utf8');
const conf = JSON.parse(readFileSync(join(__dirname, '../src-tauri/tauri.conf.json'), 'utf8'));

test('the first launch opens the Tutorial after the intro, once', () => {
  const app = ui('app.js'), intro = ui('intro.js');
  // the flag lives in app.js; the intro itself still runs on every launch
  assert.doesNotMatch(intro, /localStorage/);
  assert.match(app, /entered: firstLaunch/);
  const f = app.split('function firstLaunch')[1].split('\n  }\n')[0];
  assert.ok(f.indexOf('getItem(FIRST_KEY)') < f.indexOf('setItem(FIRST_KEY') &&
    f.indexOf('setItem(FIRST_KEY') < f.indexOf("setView('tutorial')"));
  // called when the app opens, after Get Started's line and the walkthrough start
  const enter = intro.split('function enter()')[1].split('function entered')[0];
  assert.ok(enter.lastIndexOf('tour();') < enter.lastIndexOf('entered();'));
  assert.equal((enter.match(/entered\(\);/g) || []).length, 2);   // reduced motion too
  assert.doesNotMatch(intro.split('function getStarted')[1].split('function enter()')[0], /entered/);
});

test('the update banner: Rust-side check, once per launch and every 6 h, silent offline', () => {
  const app = ui('app.js'), html = ui('index.html');
  assert.match(html, /<div class="upd" id="upd" role="status" hidden>/);
  assert.match(html, /id="upd-dl"[^>]*>Download</);
  assert.match(html, /id="upd-x"[^>]*aria-label="Dismiss"/);
  assert.match(app, /UPDATE_EVERY = 6 \* 3600 \* 1000/);
  assert.match(app, /checkUpdate\(\); setInterval\(checkUpdate, UPDATE_EVERY\)/);
  assert.match(app, /'youdaheDB v' \+ u\.version \+ ' is out'/);
  assert.match(app, /invoke\('update_check'\)\.then\(function \(u\) \{[\s\S]*?\}, function \(\) \{/);
  assert.match(app, /\$\('upd-dl'\)\.onclick = function \(\) \{ openLink\('download'\); \}/);
  assert.match(rs('update.rs'), /RELEASE_URL: &str = "https:\/\/youdahedb\.dev\/api\/beta\/release"/);
  assert.match(rs('main.rs'), /generate_handler!\[[^\]]*\bupdate_check,/);
  // the webview itself still can't reach the web
  assert.match(conf.app.security.csp, /connect-src ipc: http:\/\/ipc\.localhost$/);
});

test('Send feedback is in ⌘K and the status bar; links are fixed names', () => {
  const app = ui('app.js'), html = ui('index.html'), intro = rs('intro.rs');
  assert.match(app, /label: 'Send feedback', k: 'help', go: function \(\) \{ openLink\('feedback'\); \}/);
  assert.match(html, /<footer class="status"[\s\S]*<button id="s-feedback" type="button">Send feedback<\/button>[\s\S]*<\/footer>/);
  assert.match(app, /\$\('s-feedback'\)\.onclick = function \(\) \{ openLink\('feedback'\); \}/);
  assert.match(intro, /\("download", "https:\/\/youdahedb\.dev\/download\.html"\)/);
  assert.match(intro, /\("feedback", "https:\/\/youdahedb\.dev\/feedback\.html"\)/);
  assert.match(app, /invoke\('open_link', \{ name: name \}\)/);
});
