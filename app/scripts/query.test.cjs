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

test('SQL reaches the server verbatim and write commands are distinguished', () => {
  const statement = "SELECT * FROM people WHERE name = 'a # b --limit 4';";
  assert.deepEqual(parse(statement), {op:'sql',statement,write:false});
  assert.equal(parse("update people set name='Ada' where id=1").write,true);
  assert.equal(parse("DELETE FROM people WHERE id='a'").write,true);
  assert.equal(parse("doc get people abc").op,"docget");
});
