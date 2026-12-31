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

test('the update banner: Rust-side check, every launch, can be turned off, silent offline', () => {
  const app = ui('app.js'), html = ui('index.html');
  assert.match(html, /<div class="upd" id="upd" role="status" hidden>/);
  assert.match(html, /id="upd-dl"[^>]*>Download</);
  assert.match(html, /id="upd-x"[^>]*aria-label="Dismiss"/);
  assert.match(app, /if \(invoke\) \{[^}]*checkUpdate\(\); setInterval\(function \(\) \{ checkUpdate\(\); \}, UPDATE_EVERY\)/);
  assert.match(app, /label: 'Check for updates now', k: 'help', go: function \(\) \{ checkUpdate\(true\); \}/);
  // the opt-out is in ⌘K
  assert.match(app, /label: 'Check for updates on its own: ' \+ \(updatesOn\(\) \? 'on \(turn off\)' : 'off \(turn on\)'\), k: 'setting', go: toggleUpdates/);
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

// the update code out of app.js, run against a stand-in window
function updates(answer, saved = {}) {
  const src = ui('app.js');
  const code = src.slice(src.indexOf('  var UPDATE_EVERY'), src.indexOf('  // The first launch after install'));
  const els = {}, $ = id => els[id] || (els[id] = { hidden: true, dataset: {}, textContent: '' });
  const timers = new Map(), w = { answer, asked: 0, saved, els, timers };
  const localStorage = {
    getItem: k => (k in saved ? saved[k] : null),
    setItem: (k, v) => { saved[k] = v; }, removeItem: k => { delete saved[k]; }
  };
  let id = 0;
  const invoke = () => { w.asked++; return w.answer(); };
  Object.assign(w, new Function('$', 'invoke', 'localStorage', 'setTimeout', 'clearTimeout', 'openLink',
    code + '\nreturn { checkUpdate: checkUpdate, toggleUpdates: toggleUpdates };')(
    $, invoke, localStorage, (f, ms) => { timers.set(++id, { f, ms }); return id; }, t => timers.delete(t), () => {}));
  w.shows = () => ($('upd').hidden ? null : $('upd-msg').textContent);
  return w;
}
const settle = () => new Promise(r => setImmediate(r));
const out = v => () => Promise.resolve({ version: v });
const none = () => Promise.resolve(null);
const fails = () => Promise.reject('offline');

test('every launch asks, even right after the last answer, and shows only what it hears now', async () => {
  // what 0.1.9 saved when it found 0.1.9, before being updated to it
  const saved = { 'youdahedb.update.last': String(Date.now()), 'youdahedb.update.found': '0.1.9' };
  const w = updates(none, saved);
  w.checkUpdate(); await settle();
  assert.equal(w.asked, 1);
  assert.equal(w.shows(), null);
  w.answer = out('0.2.0');
  w.checkUpdate(); await settle();
  assert.equal(w.shows(), 'youdaheDB v0.2.0 is out');
  assert.equal(w.els['upd-dl'].hidden, false);
});

test('a check with no answer is quiet, not counted, and asked again in 10 minutes', async () => {
  const w = updates(fails);
  w.checkUpdate(); await settle();
  assert.equal(w.shows(), null);
  assert.equal(w.saved['youdahedb.update.last'], undefined);
  assert.deepEqual([...w.timers.values()].map(t => t.ms), [600000]);
  w.answer = out('0.2.0');
  [...w.timers.values()][0].f(); await settle();
  assert.equal(w.shows(), 'youdaheDB v0.2.0 is out');
  assert.equal(w.timers.size, 0);
});

test('a dismissed version stays hidden until asked for, a newer one shows', async () => {
  const w = updates(out('0.2.0'));
  w.checkUpdate(); await settle();
  w.els['upd-x'].onclick();
  w.checkUpdate(); await settle();
  assert.equal(w.shows(), null);
  w.checkUpdate(true); await settle();
  assert.equal(w.shows(), 'youdaheDB v0.2.0 is out');
  w.els['upd-x'].onclick();
  w.answer = out('0.2.1');
  w.checkUpdate(); await settle();
  assert.equal(w.shows(), 'youdaheDB v0.2.1 is out');
});

test('check now always answers, also when turned off, and closing it dismisses no version', async () => {
  const w = updates(none, { 'youdahedb.update.off': '1' });
  w.checkUpdate(); await settle();
  assert.equal(w.asked, 0);
  w.checkUpdate(true);
  assert.equal(w.shows(), 'Checking for updates…');
  await settle();
  assert.equal(w.shows(), 'You’re on the latest version.');
  assert.equal(w.els['upd-dl'].hidden, true);
  w.els['upd-x'].onclick();
  assert.equal(w.saved['youdahedb.update.dismissed'], undefined);
  w.answer = fails;
  w.checkUpdate(true); await settle();
  assert.match(w.shows(), /Couldn’t check/);
  // closed while still asking: the answer doesn't bring it back
  w.answer = none;
  w.checkUpdate(true);
  w.els['upd-x'].onclick();
  await settle();
  assert.equal(w.shows(), null);
});

test('a check on its own does not leave "Checking for updates…" up', async () => {
  for (const [answer, says] of [[none, /latest version/], [fails, /Couldn’t check/], [out('0.2.0'), /v0\.2\.0 is out/]]) {
    const w = updates(answer);
    w.checkUpdate(true);
    w.checkUpdate();
    await settle();
    assert.match(w.shows(), says);
    // and checks on its own still run after it
    const asked = w.asked;
    w.checkUpdate(); await settle();
    assert.equal(w.asked, asked + 1);
  }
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
