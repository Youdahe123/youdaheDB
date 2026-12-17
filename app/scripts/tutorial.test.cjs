const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
global.window = {};
require('../ui/tutorial.js');
const T = window.YTut;
const ui = name => readFileSync(join(__dirname, '../ui', name), 'utf8');
const vars = { port: '54321', version: '0.1.3' };
const chapter = id => T.CHAPTERS.find(c => c.id === id);
const code = (id, label) => T.fill(chapter(id).blocks.find(b => b.label === label).text, vars);

test('the chapter list, in order; MCP is marked next release', () => {
  assert.deepEqual(T.CHAPTERS.map(c => c.title), [
    'How it fits together', 'Python', 'TypeScript / Node', 'Let Claude Code write it', 'Claude via MCP'
  ]);
  assert.deepEqual(T.CHAPTERS.map(c => c.badge || null), [null, null, null, null, 'Next release']);
  assert.match(T.fill(chapter('mcp').steps[0].cap, vars), /isn’t in this version yet/);
  T.CHAPTERS.forEach(c => assert.ok(c.steps.length && c.blocks.length, c.id));
});

test('the code samples use the real SDK APIs', () => {
  const py = code('python', 'hello.py');
  assert.match(py, /^from youdahedb import Client$/m);
  assert.match(py, /db = Client\.desktop\(54321\)/);
  assert.match(py, /db\.upsert\("tutorial", "hello", \{"from": "python", "ok": True\}\)/);
  assert.match(py, /print\(db\.get_doc\("tutorial", "hello"\)\)/);
  assert.equal(code('python', 'Run'), 'python3 hello.py');

  const ts = code('node', 'hello.ts');
  assert.match(ts, /^import \{ Client \} from "youdahedb";$/m);
  assert.match(ts, /const db = Client\.desktop\(54321\);/);
  assert.match(ts, /await db\.upsert\("tutorial", "hello", \{ from: "typescript", ok: true \}\);/);
  assert.match(ts, /console\.log\(await db\.getDoc\("tutorial", "hello"\)\);/);
  assert.match(ts, /^db\.close\(\);$/m);
  assert.equal(code('node', 'Run'), 'npx tsx hello.ts');

  assert.match(code('claude', 'Prompt for Claude Code'),
    /^Use the youdaheDB Python SDK \(from youdahedb import Client\) to save each signup to a 'signups' collection\. Connect with Client\.desktop\(54321\)\.$/);
  assert.equal(code('mcp', 'Add to Claude Code'), 'claude mcp add youdahedb -- youdahedb-mcp --addr 127.0.0.1:54321');
  assert.equal(code('mcp', 'Ask Claude'), 'what collections are in my youdaheDB?');
  const mcp = chapter('mcp').steps.map(s => [s.cap, ...(s.reply || [])].join(' ')).join(' ');
  assert.match(mcp, /list_collections/);
  assert.match(mcp, /read-only/);
  assert.match(mcp, /--allow-writes/);
  const fit = chapter('fit').steps.map(s => s.cap).join(' ');
  assert.match(fit, /Client\.desktop\(\{PORT\}\)/);
  assert.match(fit, /loopback only/);
  assert.match(fit, /Reconnect after you switch projects or restart the app/);
});

test('PORT and VERSION are filled in live, with placeholders until known', () => {
  assert.equal(code('python', 'Install'),
    'pip install https://github.com/Youdahe123/youdaheDB/releases/download/v0.1.3/youdahedb-0.1.3-py3-none-any.whl');
  assert.equal(T.fill(chapter('node').blocks[0].text, { port: '1', version: '9.8.7' }),
    'npm install https://github.com/Youdahe123/youdaheDB/releases/download/v9.8.7/youdahedb-9.8.7.tgz');
  assert.equal(T.fill('Client.desktop({PORT}) v{VERSION}', {}), 'Client.desktop(PORT) v' + T.VERSION_FALLBACK);
  // the fallback version is the app's
  const conf = JSON.parse(readFileSync(join(__dirname, '../src-tauri/tauri.conf.json'), 'utf8'));
  assert.equal(T.VERSION_FALLBACK, conf.version);
  assert.equal(T.portOf('127.0.0.1:61234'), '61234');
  assert.equal(T.portOf(null), null);
  // no placeholder survives anywhere a chapter shows or copies
  T.CHAPTERS.forEach(c => {
    const all = c.blocks.map(b => b.text).concat(T.plan(c, vars).map(p => p.cap + p.text));
    all.forEach(s => assert.doesNotMatch(T.fill(s, vars), /\{PORT\}|\{VERSION\}|\bPORT\b/));
  });
});

test('the poller treats a missing collection as waiting, a down server as down', () => {
  assert.deepEqual(T.classify({ value: null, ms: 1 }, null), { state: 'wait' });
  assert.deepEqual(T.classify(null, { code: 'NOT_FOUND', message: 'no such collection: tutorial' }), { state: 'wait' });
  assert.deepEqual(T.classify(null, { code: 'ENGINE', message: 'collection tutorial does not exist' }), { state: 'wait' });
  assert.equal(T.classify(null, { code: 'OFFLINE', message: "the local server isn't running" }).state, 'down');
  assert.equal(T.classify(null, { code: 'NETWORK', message: 'connection refused' }).state, 'down');
  assert.equal(T.classify(null, { code: 'AUTH_FAILED', message: 'bad login' }).state, 'error');
  const ok = T.classify({ value: '{"from":"python","ok":true}', ms: 1 }, null);
  assert.equal(ok.state, 'ok');
  assert.equal(ok.from, 'python');
  assert.equal(T.sdkName(ok.from), 'the Python SDK');
  assert.equal(T.sdkName('typescript'), 'the TypeScript SDK');
});

test('the player: typing, steps, and the still frame for reduced motion', () => {
  const pl = T.plan(chapter('python'), vars);
  assert.equal(pl.length, 5);
  pl.forEach((p, i) => assert.equal(p.start, i ? pl[i - 1].end : 0));
  const typing = T.frame(pl, pl[1].start + pl[1].rate * 10 + 1, vars, false);
  assert.equal(typing.step, 1);
  assert.equal(typing.ide.n, 10);
  assert.ok(typing.ide.typing);
  const still = T.frame(pl, pl[1].start + 1, vars, true);
  assert.equal(still.ide.n, still.ide.text.length);
  assert.ok(!still.ide.typing);
  const run = T.frame(pl, pl[2].end - 1, vars, false);
  assert.deepEqual(run.term[1].out, ["{'from': 'python', 'ok': True}"]);
  assert.equal(T.frame(pl, T.total(pl), vars, false).app.light, 'python');
  // highlighting keeps the text and marks the API names
  const toks = T.tokens(code('python', 'hello.py'), 'py');
  assert.equal(toks.map(t => t.t).join(''), code('python', 'hello.py'));
  assert.ok(toks.some(t => t.t === 'Client' && t.c === 'l'));
  assert.ok(toks.some(t => t.t === 'upsert' && t.c === 'p'));
});

test('the view is wired: nav, ⌘K, the walkthrough link, and no inline styles', () => {
  const html = ui('index.html'), app = ui('app.js'), intro = ui('intro.js');
  assert.match(html, /<button data-view="tutorial"/);
  assert.match(html, /id="v-tutorial"/);
  assert.match(html, /<script src="tutorial\.js"><\/script>\s*<script src="app\.js">/);
  assert.doesNotMatch(html.split('id="v-tutorial"')[1].split('<div class="panel">')[0], /\sstyle=/);
  assert.match(app, /var ORDER = \[[^\]]*'tutorial'\]/);
  assert.match(app, /label: 'Open tutorial'/);
  assert.match(intro, /view: 'tutorial', at: '#tu-player'/);
  // the check reads the document with the existing command, no new Rust
  assert.match(ui('tutorial.js'), /invoke\('db_get', \{ coll: 'tutorial', id: 'hello' \}\)/);
  assert.match(readFileSync(join(__dirname, '../src-tauri/src/main.rs'), 'utf8'), /generate_handler!\[[^\]]*\bdb_get,/);
});
