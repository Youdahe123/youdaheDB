// JSON text tools for the window. They work on the server's JSON text and
// never round-trip it through JSON.parse, which would round big numbers and
// rewrite 1.0 as 1: what you edit is exactly what the server stored.
(function () {
  'use strict';

  function esc(s) {
    return s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  }

  // A lenient lexer: strings, numbers, true/false/null, punctuation,
  // whitespace and anything else, so half-typed text still highlights.
  function lex(text) {
    var out = [], i = 0, n = text.length;
    while (i < n) {
      var c = text[i], j = i + 1;
      if (c === '"') {
        while (j < n && text[j] !== '"') j += text[j] === '\\' ? 2 : 1;
        j = Math.min(j + 1, n);
        out.push({ t: 'str', s: text.slice(i, j) });
      } else if (/[-0-9]/.test(c)) {
        while (j < n && /[0-9eE.+-]/.test(text[j])) j++;
        out.push({ t: 'num', s: text.slice(i, j) });
      } else if (/[a-z]/.test(c)) {
        while (j < n && /[a-z]/.test(text[j])) j++;
        var w = text.slice(i, j);
        out.push({ t: /^(true|false|null)$/.test(w) ? 'lit' : 'other', s: w });
      } else if (/[{}\[\]:,]/.test(c)) {
        out.push({ t: 'punct', s: c });
      } else if (/\s/.test(c)) {
        while (j < n && /\s/.test(text[j])) j++;
        out.push({ t: 'ws', s: text.slice(i, j) });
      } else {
        out.push({ t: 'other', s: c });
      }
      i = j;
    }
    // a string followed by ':' is a key
    for (var k = 0, last = null; k < out.length; k++) {
      if (out[k].t === 'ws') continue;
      if (out[k].s === ':' && last && last.t === 'str') last.key = true;
      last = out[k];
    }
    return out;
  }

  var CLS = { str: 's', num: 'n', lit: 'k', other: 'bad' };
  function highlight(text) {
    return lex(text).map(function (t) {
      var cls = t.key ? 'p' : CLS[t.t];
      return cls ? '<span class="' + cls + '">' + esc(t.s) + '</span>' : esc(t.s);
    }).join('');
  }

  // Re-indents JSON text, two spaces a level; {} and [] stay on one line.
  function pretty(raw) {
    var toks = lex(raw).filter(function (t) { return t.t !== 'ws'; });
    var out = '', depth = 0;
    function nl() { out += '\n' + '  '.repeat(depth); }
    for (var i = 0; i < toks.length; i++) {
      var s = toks[i].s, next = toks[i + 1] && toks[i + 1].s;
      if (s === '{' || s === '[') {
        out += s;
        if (next === '}' || next === ']') { out += next; i++; continue; }
        depth++; nl();
      } else if (s === '}' || s === ']') {
        depth = Math.max(0, depth - 1); nl(); out += s;
      } else if (s === ',') {
        out += ','; nl();
      } else if (s === ':') {
        out += ': ';
      } else {
        out += s;
      }
    }
    return out;
  }

  // The top-level fields of an object as [name, raw value text], in order.
  function fields(raw) {
    var toks = lex(raw).filter(function (t) { return t.t !== 'ws'; });
    var out = [], depth = 0, key = null, start = -1;
    function push(end) {
      if (key && start >= 0 && end > start) {
        var name;
        try { name = JSON.parse(key.s); } catch (e) { name = key.s; }
        out.push([name, toks.slice(start, end).map(function (t) { return t.s; }).join('')]);
      }
      key = null; start = -1;
    }
    for (var i = 0; i < toks.length; i++) {
      var s = toks[i].s;
      if (depth === 1 && start < 0 && toks[i].key) { key = toks[i]; continue; }
      if (depth === 1 && start < 0 && s === ':') { start = i + 1; continue; }
      if (depth === 1 && s === ',') { push(i); continue; }
      if (s === '{' || s === '[') depth++;
      else if (s === '}' || s === ']') { depth--; if (depth === 0) push(i); }
    }
    return out;
  }

  // How a raw value reads in a table cell: [text, kind].
  function cell(v) {
    if (v == null) return ['', 'none'];
    var c = v[0];
    if (c === '"') { try { return [JSON.parse(v), 'str']; } catch (e) { return [v, 'str']; } }
    if (c === '{') { var n = fields(v).length; return [n ? '{' + n + (n === 1 ? ' field}' : ' fields}') : '{}', 'obj']; }
    if (c === '[') {
      var d = 0, items = 0, any = false;
      lex(v).forEach(function (t) {
        if (t.t === 'ws') return;
        if (t.s === '[' || t.s === '{') { if (d === 1) any = true; d++; }
        else if (t.s === ']' || t.s === '}') d--;
        else if (d === 1) { any = true; if (t.s === ',') items++; }
      });
      return [any ? '[' + (items + 1) + ']' : '[]', 'obj'];
    }
    if (v === 'true' || v === 'false' || v === 'null') return [v, 'lit'];
    return [v, 'num'];
  }

  window.YJ = { esc: esc, lex: lex, highlight: highlight, pretty: pretty, fields: fields, cell: cell };
})();
