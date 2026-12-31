// The What's new popup: who sees it, and how it is wired.
const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const ui = name => readFileSync(join(__dirname, '../ui', name), 'utf8');
const conf = JSON.parse(readFileSync(join(__dirname, '../src-tauri/tauri.conf.json'), 'utf8'));
const window = {};
new Function('window', ui('news.js'))(window);
const { news, pending } = window.YNews;
const storage = init => {
  const m = new Map(Object.entries(init));
  return Object.assign((k, v) => (v === undefined ? m.get(k) ?? null : void m.set(k, v)), { m });
};

test('an updated app shows the news until it is closed; a new install never does', () => {
  for (const k of ['youdahedb.tutorial.shown', 'youdahedb.update.last', 'youdahedb.query.text']) {
    const s = storage({ [k]: '1' });
    assert.equal(pending(s), true, k);
    assert.equal(pending(s), true, 'quitting before closing it shows it again');
  }
  assert.equal(pending(storage({ 'youdahedb.news.seen': '0.0.1' })), true);
  assert.equal(pending(storage({ 'youdahedb.news.seen': news.version, 'youdahedb.tutorial.shown': '1' })), false);
  const fresh = storage({});
  assert.equal(pending(fresh), false);
  fresh('youdahedb.tutorial.shown', '1'); // its second launch
  assert.equal(pending(fresh), false);
});

test('the news is for this version or an earlier one, and has something to say', () => {
  const n = v => v.split('.').map(Number).reduce((a, x) => a * 1000 + x, 0);
  assert.match(news.version, /^\d+\.\d+\.\d+$/);
  assert.ok(n(news.version) <= n(conf.version), news.version + ' > ' + conf.version);
  assert.ok(news.title && news.items.length && news.items.every(i => i.h && i.p) && news.ask);
});

test('it opens between the intro and the walkthrough, and from ⌘K', () => {
  const app = ui('app.js'), html = ui('index.html'), intro = ui('intro.js');
  assert.match(html, /id="news" role="dialog" aria-modal="true" aria-labelledby="news-h" hidden/);
  assert.ok(html.indexOf('src="news.js"') < html.indexOf('src="app.js"'));
  // decided before the first launch's own checks can save anything
  assert.ok(app.indexOf('YNews.mount(') < app.indexOf('checkUpdate(); setInterval'));
  assert.match(app, /news: news\.first/);
  assert.match(app, /label: 'What’s new', k: 'help', go: news\.show/);
  assert.match(app, /if \(YIntro\.open\(\) \|\| news\.open\(\)\) return;/);
  assert.match(intro, /if \(!\(app && app\.news && app\.news\(tour\)\)\) tour\(\);/);
  // enter() never starts the walkthrough on its own
  assert.doesNotMatch(intro.split('function enter()')[1].split('function begin()')[0], /tour\(\)/);
});
