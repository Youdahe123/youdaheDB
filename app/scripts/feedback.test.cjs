// The one-time feedback request: runs app.js's own code for it against a fake
// page and storage.
const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const read = p => readFileSync(join(__dirname, '..', p), 'utf8');
const app = read('ui/app.js');
const between = (a, b) => { const s = app.split(a); assert.equal(s.length, 2, a); return a + s[1].split(b)[0]; };
const source = between("  function store(k, v)", "  function updatesOn()") +
  between("  var FIRST_KEY =", "  function firstLaunch()") +
  between("  var ASK_DONE =", "  /* ── ⌘K") + 'askFeedback();';
const HOUR = 3600 * 1000;

function launch(data, now, { update = false, broken = false } = {}) {
  const els = { upd: { hidden: !update }, ask: { hidden: true }, 'ask-go': {}, 'ask-x': {} };
  const opened = [];
  const localStorage = {
    getItem: k => { if (broken) throw Error(); return k in data ? data[k] : null; },
    setItem: (k, v) => { if (broken) throw Error(); data[k] = String(v); },
    removeItem: k => { delete data[k]; },
  };
  new Function('$', 'localStorage', 'openLink', 'Date', source)(id => els[id], localStorage, n => opened.push(n), { now: () => now });
  return { els, opened, asking: !els.ask.hidden };
}

test('someone who used an earlier version is asked on the next launch', () => {
  assert.equal(launch({ 'youdahedb.tutorial.shown': '1' }, HOUR).asking, true);
});

test('a new user is asked a day after the first launch, not before', () => {
  const data = {};
  assert.equal(launch(data, HOUR).asking, false);
  data['youdahedb.tutorial.shown'] = '1'; // the first launch ended
  assert.equal(launch(data, 24 * HOUR).asking, false);
  assert.equal(launch(data, 25 * HOUR).asking, true);
});

test('answering or dismissing ends it for good', () => {
  for (const [button, opened] of [['ask-go', ['feedback-prompt']], ['ask-x', []]]) {
    const data = { 'youdahedb.tutorial.shown': '1' };
    const a = launch(data, HOUR);
    a.els[button].onclick();
    assert.equal(a.els.ask.hidden, true);
    assert.deepEqual(a.opened, opened);
    assert.equal(launch(data, 1000 * HOUR).asking, false);
  }
});

test('the update banner wins the row; without storage nothing is asked', () => {
  assert.equal(launch({ 'youdahedb.tutorial.shown': '1' }, HOUR, { update: true }).asking, false);
  assert.equal(launch({}, HOUR, { broken: true }).asking, false);
  assert.match(app.split('function showUpdate')[1].split('\n  }\n')[0], /\$\('ask'\)\.hidden = true/);
});

test('the button opens the feedback form, marked as coming from the prompt', () => {
  assert.match(read('ui/index.html'), /<div class="upd" id="ask" role="status" hidden>/);
  assert.match(read('src-tauri/src/intro.rs'), /"feedback-prompt",\s*"https:\/\/youdahedb\.dev\/feedback\.html\?from=app-prompt"/);
});
