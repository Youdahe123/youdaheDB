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

test('Get Started compresses, the stack vanishes, then the white line shows, on every launch', () => {
  const ui = name => readFileSync(join(__dirname, '../ui', name), 'utf8');
  const js = ui('intro.js');
  // every launch: init always runs start(), no first-run flag
  assert.match(js, /init: function \(api\) \{[^}]*start\(\);/);
  assert.doesNotMatch(js, /intro_seen|localStorage/);
  // compress, then vanish, then the line: never at the same time
  const g = js.split('function getStarted')[1].split('function end')[0];
  const c = g.indexOf("cine.pose('closed'"), v = g.indexOf("classList.add('vanish')"), e = g.indexOf('later(VANISH_MS, end)');
  assert.ok(c > 0 && c < v && v < e);
  const end = js.split('function end')[1].split('function enter')[0];
  assert.ok(end.indexOf("add('vanish')") < end.indexOf("classList.add('on')"));
  assert.doesNotMatch(js, /speechSynthesis|speak_welcome/);
  const css = ui('intro.css');
  assert.match(css, /\.gate\.vanish \.g-left[^{]*\{opacity:0\}/);
  assert.match(css, /\.g-end \.e1\{[^}]*color:var\(--t0\)/);
  assert.match(css, /\.g-end \.e2\{[^}]*color:var\(--t0\)/);
  // in this order
  const html = ui('index.html').split('id="g-end"')[1].split('</div>')[0];
  assert.ok(html.indexOf('Thanks for choosing youdaheDB.') < html.indexOf('Build cool sh'));
});
