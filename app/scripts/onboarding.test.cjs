// First-launch Tutorial, the update banner and Send feedback: wiring checks
// (the window's scripts need a DOM, so these read the sources).
const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const ui = name => readFileSync(join(__dirname, '../ui', name), 'utf8');
const rs = name => readFileSync(join(__dirname, '../src-tauri/src', name), 'utf8');
const conf = JSON.parse(readFileSync(join(__dirname, '../src-tauri/tauri.conf.json'), 'utf8'));

test('the first launch opens the Tutorial after the walkthrough, once', () => {
  const app = ui('app.js'), intro = ui('intro.js');
  // the flag lives in app.js; the intro itself still runs on every launch
  assert.doesNotMatch(intro, /localStorage/);
  assert.match(app, /toured: firstLaunch/);
  const f = app.split('function firstLaunch')[1].split('\n  }\n')[0];
  assert.ok(f.indexOf('getItem(FIRST_KEY)') < f.indexOf('setItem(FIRST_KEY') &&
    f.indexOf('setItem(FIRST_KEY') < f.indexOf("setView('tutorial')"));
  // only when the walkthrough is finished or closed, after its own view change
  const end = intro.split('function endTour(done)')[1].split('\n  }\n')[0];
  assert.ok(end.indexOf('if (!done) return;') < end.indexOf('app.toured()'));
  assert.ok(end.indexOf('app.setView(') < end.indexOf('app.toured()'));
  assert.equal((intro.match(/app\.toured\(\)/g) || []).length, 1);
  // nothing opens over a walkthrough step any more
  assert.doesNotMatch(intro.split('function enter()')[1].split('/* ── 4:')[0], /toured|entered/);
});

test('the update banner: Rust-side check, at most daily, can be turned off, silent offline', () => {
  const app = ui('app.js'), html = ui('index.html');
  assert.match(html, /<div class="upd" id="upd" role="status" hidden>/);
  assert.match(html, /id="upd-dl"[^>]*>Download</);
  assert.match(html, /id="upd-x"[^>]*aria-label="Dismiss"/);
  assert.match(app, /UPDATE_EVERY = 6 \* 3600 \* 1000, UPDATE_GAP = 24 \* 3600 \* 1000/);
  assert.match(app, /checkUpdate\(\); setInterval\(checkUpdate, UPDATE_EVERY\)/);
  assert.match(app, /'youdaheDB v' \+ version \+ ' is out'/);
  assert.match(app, /invoke\('update_check'\)\.then\(function \(u\) \{[\s\S]*?\}, function \(\) \{/);
  // at most once a day: the last answer's time is kept and checked first
  const c = app.split('function checkUpdate()')[1].split('\n  }\n')[0];
  assert.ok(c.indexOf('updatesOn()') < c.indexOf('UPDATE_GAP') && c.indexOf('UPDATE_GAP') < c.indexOf("invoke('update_check')"));
  assert.match(c, /store\(ULAST, String\(Date\.now\(\)\)\)/);
  // the opt-out is in ⌘K
  assert.match(app, /label: 'Check for updates: ' \+ \(updatesOn\(\) \? 'on \(turn off\)' : 'off \(turn on\)'\), k: 'setting', go: toggleUpdates/);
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

test('Join Discord is in ⌘K, the status bar and on the homepage, all through one redirect', () => {
  const app = ui('app.js'), html = ui('index.html');
  const web = name => readFileSync(join(__dirname, '../../web', name), 'utf8');
  assert.match(app, /label: 'Join the Discord', k: 'help', go: function \(\) \{ openLink\('discord'\); \}/);
  assert.match(html, /<footer class="status"[\s\S]*<button id="s-discord" type="button">Join Discord<\/button>[\s\S]*<\/footer>/);
  assert.match(app, /\$\('s-discord'\)\.onclick = function \(\) \{ openLink\('discord'\); \}/);
  assert.match(rs('intro.rs'), /\("discord", "https:\/\/youdahedb\.dev\/discord"\)/);
  assert.match(web('_redirects'), /^\/discord +https:\/\/discord\.gg\/\w+ 302$/m);
  assert.equal(web('home.html').match(/href="\/discord"/g).length, 3);
  // an invite written anywhere else would be missed when it changes
  assert.doesNotMatch(web('home.html') + app + html + rs('intro.rs'), /discord\.gg/);
});
