// The editor supports CLI reads and desktop graph traversals, one per line. Parsing happens here so
// an error can point at the column it's about; the server still checks
// everything and its errors are shown verbatim.
(function () {
  'use strict';

  var COLL = /^[A-Za-z0-9_-]{1,64}$/;
  var SEG = /^[A-Za-z0-9_-]{1,64}$/;
  var OPS = { '=': 'eq', 'eq': 'eq', '>': 'gt', 'gt': 'gt', '>=': 'gte', 'gte': 'gte', '<': 'lt', 'lt': 'lt', '<=': 'lte', 'lte': 'lte' };
  var WRITES = /^(put|delete|insert|replace|upsert|patch|create|drop)$/;

  // Words split on spaces; "double quoted" words are JSON strings and may
  // hold spaces. `#` starts a comment.
  function words(line) {
    var out = [], i = 0, n = line.length;
    while (i < n) {
      var c = line[i];
      if (/\s/.test(c)) { i++; continue; }
      if (c === '#') { out.comment = i; break; }
      var j = i;
      if (c === '"') {
        j++;
        while (j < n && line[j] !== '"') j += line[j] === '\\' ? 2 : 1;
        if (j >= n) return { error: 'this string has no closing quote', from: i, to: n };
        j++;
        out.push({ s: line.slice(i, j), from: i, to: j, quoted: true });
      } else {
        while (j < n && !/\s/.test(line[j])) j++;
        out.push({ s: line.slice(i, j), from: i, to: j, quoted: false });
      }
      i = j;
    }
    return out;
  }

  function fail(msg, w, line) {
    var from = w ? w.from : line.length, to = w ? w.to : line.length + 1;
    return { error: msg, from: from, to: to };
  }

  // A word as text: a quoted word is decoded.
  function text(w) {
    if (!w.quoted) return w.s;
    try { return JSON.parse(w.s); } catch (e) { return null; }
  }

  // A find value as JSON: JSON if it is JSON, else a bare word is a string
  // (the CLI's rule: city = London).
  function value(w) {
    if (w.quoted) return w.s;
    try { JSON.parse(w.s); return w.s; } catch (e) { return JSON.stringify(w.s); }
  }

  function parse(line) {
    // Keep SQL quoting and literal question marks intact for the server parser.
    if (/^\s*(select|create\s+table|insert\s+into|update|delete\s+from)\b/i.test(line)) {
      return { op: 'sql', statement: line, write: !/^\s*select\b/i.test(line) };
    }
    var ws = words(line);
    if (ws.error) return ws;
    // --limit N, anywhere after the command
    var limit = 100;
    for (var k = 0; k < ws.length; k++) {
      if (ws[k].s === '--limit') {
        var nw = ws[k + 1];
        if (!nw || !/^[0-9]+$/.test(nw.s) || +nw.s < 1 || +nw.s > 1000) return fail('--limit takes a number from 1 to 1000', nw || ws[k], line);
        limit = +nw.s;
        ws.splice(k, 2); k--;
      }
    }
    if (!ws.length) return { empty: true };
    var w0 = ws[0], cmd = w0.s.toLowerCase(), rest = ws.slice(1);
    if (cmd === 'doc' || cmd === 'index') {
      if (!rest.length) return fail(cmd === 'doc' ? 'expected get, list or find after doc' : 'expected list after index', null, line);
      var sub = rest[0].s.toLowerCase();
      if (WRITES.test(sub)) return fail('writes aren’t supported in the query editor yet: use Data to change documents', rest[0], line);
      if (cmd === 'index') {
        if (sub !== 'list') return fail('expected list after index', rest[0], line);
        cmd = '@indexes';
      } else if (sub === 'get' || sub === 'list' || sub === 'find') {
        cmd = sub === 'get' ? '@docget' : sub === 'list' ? '@doclist' : 'find';
      } else return fail('expected get, list or find after doc', rest[0], line);
      rest = rest.slice(1);
    } else if (WRITES.test(cmd)) {
      return fail('writes aren’t supported in the query editor yet: use Data to change documents', w0, line);
    }
    function coll(i) {
      var w = rest[i];
      if (!w) return fail('expected a collection name', null, line);
      if (!COLL.test(w.s)) return fail('a collection name is 1 to 64 of A-Z a-z 0-9 _ -', w, line);
      return null;
    }
    function extra(n) { return rest.length > n ? fail('unexpected word', rest[n], line) : null; }
    var e;
    switch (cmd) {
      case 'traverse':
        if ((e = coll(0))) return e;
        if (!rest[1] || !text(rest[1])) return fail('expected a starting node', rest[1], line);
        if (!rest[2] || !/^(?:[1-9]|1[0-6])$/.test(rest[2].s)) return fail('depth must be 1 to 16', rest[2], line);
        var direction = rest[3] ? rest[3].s : 'out';
        if (!/^(out|in|both)$/.test(direction)) return fail('expected out, in or both', rest[3], line);
        return extra(5) || { op: 'traverse', graph: rest[0].s, start: text(rest[1]), depth: +rest[2].s,
          direction: direction, label: rest[4] ? text(rest[4]) : null, limit: limit };
      case 'collections':
        return extra(0) || { op: 'collections' };
      case '@indexes':
        return coll(0) || extra(1) || { op: 'indexes', coll: rest[0].s };
      case '@docget':
        if ((e = coll(0))) return e;
        if (!rest[1]) return fail('expected a document id', null, line);
        return extra(2) || { op: 'docget', coll: rest[0].s, id: text(rest[1]) };
      case '@doclist':
        if ((e = coll(0))) return e;
        var after = null;
        if (rest[1]) {
          if (rest[1].s !== 'after') return fail('expected after ID, or nothing', rest[1], line);
          if (!rest[2]) return fail('expected the id to start after', null, line);
          after = text(rest[2]);
          if ((e = extra(3))) return e;
        }
        return { op: 'doclist', coll: rest[0].s, after: after, limit: limit };
      case 'find':
        if ((e = coll(0))) return e;
        var pw = rest[1];
        if (!pw) return fail('expected a field path, like age or address.city', null, line);
        var segs = pw.s.split('.');
        if (segs.length > 8 || !segs.every(function (s) { return SEG.test(s); }))
          return fail('a path is up to 8 names of A-Z a-z 0-9 _ - joined with dots', pw, line);
        var conds = [];
        for (var i = 2; i < rest.length; i += 2) {
          var ow = rest[i], o = OPS[ow.s.toLowerCase()];
          if (!o) return fail('expected an operator: = > >= < <=', ow, line);
          if (!rest[i + 1]) return fail('expected a value after ' + ow.s, null, line);
          conds.push({ o: o, w: ow, v: value(rest[i + 1]) });
        }
        if (!conds.length) return fail('expected a condition, like = 36 or >= 18', null, line);
        if (conds.length > 2) return fail('at most two conditions: a lower and an upper bound', conds[2].w, line);
        if (conds[0].o === 'eq') {
          if (conds.length > 1) return fail('= can’t be combined with another condition', conds[1].w, line);
          return { op: 'find', coll: rest[0].s, path: pw.s, cond: { op: 'eq', value: conds[0].v }, limit: limit };
        }
        var r = { op: 'range', lower: null, lower_inclusive: false, upper: null, upper_inclusive: false };
        for (var c = 0; c < conds.length; c++) {
          var x = conds[c];
          if (x.o === 'eq') return fail('= can’t be combined with another condition', x.w, line);
          var low = x.o === 'gt' || x.o === 'gte';
          if (low ? r.lower != null : r.upper != null) return fail('two ' + (low ? 'lower' : 'upper') + ' bounds: use one > or >= and one < or <=', x.w, line);
          if (low) { r.lower = x.v; r.lower_inclusive = x.o === 'gte'; } else { r.upper = x.v; r.upper_inclusive = x.o === 'lte'; }
        }
        return { op: 'find', coll: rest[0].s, path: pw.s, cond: r, limit: limit };
      case 'get':
        if (!rest[0]) return fail('expected a key', null, line);
        return extra(1) || { op: 'get', key: text(rest[0]) };
      case 'scan':
        if ((e = extra(2))) return e;
        return { op: 'scan', start: rest[0] ? text(rest[0]) : null, end: rest[1] ? text(rest[1]) : null, limit: limit };
      default:
        return fail('unknown command: try traverse, find, doc get, doc list, get, scan, collections or index list', w0, line);
    }
  }

  // Where a server's SQL error points in `line`, or null if it names no
  // place: { from, to } around the word or string there, and the message
  // without its position. The server counts characters; strings here index
  // UTF-16 units, where an emoji takes two.
  function locate(line, message) {
    var m = /^line 1, column (\d+): /.exec(message);
    if (!m) return null;
    var from = Array.from(line).slice(0, m[1] - 1).join('').length;
    var token = /^(?:'(?:[^']|'')*'?|[\w.+-]+|.)/u.exec(line.slice(from));
    return { from: from, to: from + (token ? token[0].length : 1), message: message.slice(m[0].length) };
  }

  // Colours a line by the role of each word.
  var KW = /^(select|where|from|order|by|limit|asc|desc|and|values|into|table|set|traverse|both|out|in|doc|index|find|get|list|scan|collections|after|--limit)$/i;
  function highlightLine(line) {
    var esc = window.YJ.esc;
    var ws = words(line);
    if (ws.error) return esc(line);
    var out = '', at = 0, cmd = ws[0] ? ws[0].s.toLowerCase() : '';
    var sub = ws[1] ? ws[1].s.toLowerCase() : '';
    var base = cmd === 'doc' || cmd === 'index' ? 2 : 1; // first argument
    var isFind = cmd === 'find' || (cmd === 'doc' && sub === 'find');
    var isDoc = isFind || (cmd === 'doc') || cmd === 'index';
    ws.forEach(function (w, i) {
      out += esc(line.slice(at, w.from));
      var cls = '';
      var arg = i - base;
      if (i < base || KW.test(w.s)) cls = 'k';
      else if (OPS[w.s]) cls = '';
      else if (isDoc && arg === 0) cls = 'l';
      else if (isFind && arg === 1) cls = 'p';
      else if (w.quoted) cls = 's';
      else if (/^-?[0-9]/.test(w.s)) cls = 'n';
      else if (/^(true|false|null)$/.test(w.s)) cls = 'k';
      else cls = isFind && arg > 1 ? 's' : '';
      out += cls ? '<span class="' + cls + '">' + esc(w.s) + '</span>' : esc(w.s);
      at = w.to;
    });
    var rest = line.slice(at);
    if (ws.comment != null) {
      var ci = ws.comment - at;
      out += esc(rest.slice(0, ci)) + '<span class="c">' + esc(rest.slice(ci)) + '</span>';
    } else out += esc(rest);
    return out;
  }
  function highlight(text) {
    return text.split('\n').map(highlightLine).join('\n') + '\n';
  }

  window.YQ = { parse: parse, highlight: highlight, locate: locate };
})();
