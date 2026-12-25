const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync, readdirSync } = require('node:fs');
const { join } = require('node:path');
const dir = join(__dirname, '../ui');
const src = readFileSync(join(dir, 'keys.js'), 'utf8');

function load(platform) {
  const titled = { title: 'Data  ⌘2' }, kbd = { children: [], textContent: '⌘K' };
  const document = { querySelectorAll: q => (q.includes('[title]') ? [titled] : [kbd]) };
  const window = {};
  new Function('window', 'document', 'navigator', src)(window, document, { platform });
  return { K: window.YKeys, titled, kbd };
}

test('Windows and Linux show Ctrl names, a Mac keeps its own', () => {
  for (const p of ['Win32', 'Linux x86_64']) {
    const { K, titled, kbd } = load(p);
    assert.equal(K.mac, false);
    assert.equal(titled.title, 'Data  Ctrl+2');
    assert.equal(kbd.textContent, 'Ctrl+K');
    assert.equal(K.fix('`⌘S` saves, `⌘↵` runs'), '`Ctrl+S` saves, `Ctrl+Enter` runs');
  }
  const { K, titled, kbd } = load('MacIntel');
  assert.equal(K.mac, true);
  assert.equal(titled.title, 'Data  ⌘2');
  assert.equal(kbd.textContent, '⌘K');
  assert.equal(K.fix('⌘↵'), '⌘↵');
});

test('every Mac shortcut shown from a script goes through YKeys.fix', () => {
  for (const f of readdirSync(dir).filter(f => f.endsWith('.js') && f !== 'keys.js')) {
    readFileSync(join(dir, f), 'utf8').split('\n').forEach((line, i) => {
      if (!line.includes('⌘') || /^\s*(\/\/|\/\*)/.test(line)) return;
      // the walkthrough's STEPS are fixed where they're drawn
      const steps = f === 'intro.js' && /^\s*(p: |\{ h: )'/.test(line);
      assert.ok(steps || line.includes('YKeys.fix('), f + ':' + (i + 1));
    });
  }
});
