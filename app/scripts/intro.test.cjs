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

test('Get Started compresses, then shows the welcome line, on every launch', () => {
  const ui = name => readFileSync(join(__dirname, '../ui', name), 'utf8');
  const js = ui('intro.js');
  // every launch: init always runs start(), no first-run flag
  assert.match(js, /init: function \(api\) \{[^}]*start\(\);/);
  assert.doesNotMatch(js, /intro_seen|localStorage/);
  // compress, then the line
  const g = js.split('function getStarted')[1].split('function end')[0];
  assert.ok(g.indexOf("cine.pose('closed'") < g.indexOf('later(CLOSE2_MS, end)'));
  assert.ok(!g.includes("pose('zoom'"), 'the zoom comes after the line, not before');
  const end = js.split('function end')[1].split('function enter')[0];
  assert.ok(end.indexOf("classList.add('on')") < end.indexOf("pose('zoom'"));
  // no voice
  assert.doesNotMatch(js, /speechSynthesis|speak_welcome/);
  // shown in this order
  const html = ui('index.html').split('id="g-end"')[1].split('</div>')[0];
  assert.ok(html.indexOf('Build cool sh') < html.indexOf('Thanks for choosing youdaheDB.'));
});
