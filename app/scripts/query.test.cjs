const test = require('node:test');
const assert = require('node:assert/strict');
global.window = {};
require('../ui/query.js');
const { parse } = window.YQ;

test('traversal defaults and quoted ids', () => {
  assert.deepEqual(parse('traverse friends "Ada L" 2'), {
    op: 'traverse', graph: 'friends', start: 'Ada L', depth: 2,
    direction: 'out', label: null, limit: 100
  });
  assert.deepEqual(parse('traverse friends ada 16 both knows --limit 5'), {
    op: 'traverse', graph: 'friends', start: 'ada', depth: 16,
    direction: 'both', label: 'knows', limit: 5
  });
});

test('invalid traversal highlights the offending token', () => {
  for (const token of ['0', '17', '-1', '1.2', 'x']) {
    const line = 'traverse friends ada ' + token;
    const result = parse(line);
    assert.match(result.error, /depth/);
    assert.equal(line.slice(result.from, result.to), token);
  }
  assert.match(parse('traverse friends ada 2 sideways').error, /direction|expected/);
  assert.match(parse('traverse friends ada 2 --limit 1001').error, /limit/);
});
