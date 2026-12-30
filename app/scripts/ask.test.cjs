// The question card: when it shows, and that only Send sends.
const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const src = readFileSync(join(__dirname, '../ui/ask.js'), 'utf8');
const storage = () => {
  const m = new Map();
  return (k, v) => (v === undefined ? m.get(k) ?? null : void m.set(k, v));
};
function rig(store = storage(), send = async () => {}) {
  const els = {}, sent = [], state = { busy: false };
  let tick;
  const el = id => (els[id] ??= {
    hidden: id === 'askcard', value: '', textContent: '', disabled: false, on: {},
    addEventListener(t, f) { this.on[t] = f; }, focus() {}, checkValidity() { return !this.value || /.@./.test(this.value); }
  });
  const window = {};
  new Function('window', 'document', 'setInterval', 'setTimeout', 'clearTimeout', src)(
    window, { getElementById: el }, f => { tick = f; }, () => 0, () => {});
  const ask = window.YAsk.mount({ store, busy: () => state.busy, send: (...a) => { sent.push(a); return send(...a); } });
  return { ask, el, sent, state, store, due: window.YAsk.due, tick: () => tick(), submit: () => el('askcard-form').onsubmit({ preventDefault() {} }) };
}
const flush = () => new Promise(r => setImmediate(r));

test('it waits for three queries, shows once, and never again', () => {
  const r = rig();
  r.ask.ran(); r.ask.ran();
  assert.equal(r.el('askcard').hidden, true);
  r.ask.ran();
  assert.equal(r.el('askcard').hidden, false);
  r.el('askcard-x').onclick();
  assert.equal(r.el('askcard').hidden, true);
  r.ask.ran(); r.tick();
  assert.equal(r.el('askcard').hidden, true);
  const next = rig(r.store); // a later launch
  next.ask.ran(); next.tick();
  assert.equal(next.el('askcard').hidden, true);
  assert.equal(r.sent.length + next.sent.length, 0, 'nothing sent without Send');
});

test('or for a later day, and not over the intro or the news', () => {
  const s = storage(), r = rig(s);
  assert.equal(r.due(s, 'Mon'), false);
  assert.equal(r.due(s, 'Mon'), false);
  assert.equal(r.due(s, 'Tue'), true);
  r.state.busy = true;
  r.tick();
  assert.equal(r.el('askcard').hidden, true);
  r.state.busy = false;
  r.tick();
  assert.equal(r.el('askcard').hidden, false);
});

test('a failed send keeps the text and can be tried again', async () => {
  let fail = true;
  const r = rig(storage(), async () => { if (fail) throw 'offline'; });
  r.ask.open('Any trouble?');
  r.submit();
  assert.equal(r.sent.length, 0, 'an empty answer is not sent');
  r.el('askcard-msg').value = 'a game';
  r.el('askcard-email').value = 'nope';
  r.submit();
  assert.equal(r.sent.length, 0, 'nor one with a bad email');
  r.el('askcard-email').value = '';
  r.submit(); r.submit();
  assert.equal(r.sent.length, 1, 'a double press sends once');
  await flush();
  assert.equal(r.el('askcard-note').textContent, 'offline');
  assert.equal(r.el('askcard-msg').value, 'a game');
  fail = false;
  r.submit();
  await flush();
  assert.deepEqual(r.sent[1], ['Any trouble?', 'a game', '']);
  assert.equal(r.el('askcard-form').hidden, true);
});

test('what follows the popup runs once, after the card closes', () => {
  const r = rig();
  let ran = 0;
  r.ask.open('Any trouble?', () => ran++);
  assert.equal(ran, 0);
  r.el('askcard-x').onclick();
  r.el('askcard-x').onclick();
  assert.equal(ran, 1);
});
