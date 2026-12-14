const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');

test('intro layer geometry survives the packaged WebView style policy', () => {
  const ui = name => readFileSync(join(__dirname, '../ui', name), 'utf8');
  const layers = ui('index.html').match(/<li class="ly wt"[^>]*>/g);
  assert.equal(layers.length, 5);
  const css = ui('intro.css');
  layers.forEach((tag, index) => {
    // style-src 'self' drops inline attributes, even when dev displays them.
    assert.doesNotMatch(tag, /\sstyle=/);
    const selector = '.g-layers>.ly:nth-child(' + (index + 1) + ')';
    const rule = css.split(selector)[1]?.split('}')[0] || '';
    assert.ok(rule.includes('--i:' + index + ';'));
    assert.ok(rule.includes('--w:' + [28, 42, 58, 78, 100][index] + '%'));
  });
});
