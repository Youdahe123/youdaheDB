const test = require('node:test');
const assert = require('node:assert/strict');
const { readFileSync, existsSync, statSync } = require('node:fs');
const { join } = require('node:path');
global.window = {};
require('../ui/tutorial.js');
const T = window.YTut;
const ui = name => readFileSync(join(__dirname, '../ui', name), 'utf8');
const conf = JSON.parse(readFileSync(join(__dirname, '../src-tauri/tauri.conf.json'), 'utf8'));
const vars = { port: '54321', version: '0.1.3' };
const chapter = id => T.CHAPTERS.find(c => c.id === id);
const code = (id, label) => T.fill(chapter(id).blocks.find(b => b.label === label).text, vars);

test('the chapters, in order; only Python and TypeScript have videos; MCP is next release', () => {
  assert.deepEqual(T.CHAPTERS.map(c => c.title), [
    'Python', 'TypeScript / Node', 'Let Claude Code write it', 'Claude via MCP'
  ]);
  assert.deepEqual(T.CHAPTERS.map(c => c.dur || null), ['0:29', '0:36', null, null]);
  assert.deepEqual(T.CHAPTERS.map(c => c.badge || null), [null, null, null, 'Next release']);
  assert.match(chapter('mcp').about, /isn’t in this version/);
  assert.ok(chapter('claude').about && !chapter('claude').video);
  T.CHAPTERS.forEach(c => assert.ok(c.title && c.line, c.id));
});

test('each video, caption track and poster is bundled with the app', () => {
  const dist = join(__dirname, '../src-tauri', conf.build.frontendDist);
  T.CHAPTERS.filter(c => c.video).forEach(c => {
    ['.mp4', '.vtt', '.jpg'].forEach(ext => {
      const f = join(dist, c.video + ext);
      assert.ok(existsSync(f) && statSync(f).size > 0, f);
    });
    assert.match(readFileSync(join(dist, c.video + '.vtt'), 'utf8'), /^WEBVTT/);
  });
});

test('the CSP lets the window play its own media and nothing else', () => {
  const csp = conf.app.security.csp;
  assert.match(csp, /(^|; )media-src 'self'(;|$)/);
  assert.match(csp, /default-src 'self'/);
});

test('the code samples use the real SDK APIs', () => {
  const py = code('python', 'Save this as hello.py');
  assert.match(py, /^from youdahedb import Client$/m);
  assert.match(py, /db = Client\.desktop\(\)$/m);
  assert.match(py, /db\.upsert\("tutorial", "hello", \{"from": "python", "ok": True\}\)/);
  assert.match(py, /print\(db\.get_doc\("tutorial", "hello"\)\)/);
  assert.equal(code('python', 'Run it'), 'python3 hello.py');

  const ts = code('node', 'Save this as hello.ts');
  assert.match(ts, /^import \{ Client \} from "youdahedb";$/m);
  assert.match(ts, /const db = Client\.desktop\(\);/);
  assert.match(ts, /await db\.upsert\("tutorial", "hello", \{ from: "typescript", ok: true \}\);/);
  assert.match(ts, /console\.log\(await db\.getDoc\("tutorial", "hello"\)\);/);
  assert.match(ts, /db\.close\(\);/);
  assert.equal(code('node', 'Run it'), 'npx tsx hello.ts');

  assert.match(code('claude', 'Prompt for Claude Code'),
    /^Use the youdaheDB Python SDK \(from youdahedb import Client\) to save each signup to a 'signups' collection\. Connect with Client\.desktop\(\), no arguments: it finds the youdaheDB app's port and login itself\.$/);
});

test('the TypeScript sample has no top-level await (tsx runs a default project as CommonJS)', () => {
  const ts = code('node', 'Save this as hello.ts');
  assert.match(ts, /^async function main\(\) \{$/m);
  assert.match(ts, /^main\(\);$/m);
  // every await is inside main(): indented, between its braces
  const body = ts.split(/^async function main\(\) \{$/m)[1].split(/^\}$/m)[0];
  assert.equal((ts.match(/\bawait\b/g) || []).length, (body.match(/\bawait\b/g) || []).length);
  ts.split('\n').filter(l => /\bawait\b/.test(l)).forEach(l => assert.match(l, /^\s+/, l));
});

test('PORT and VERSION are filled in live, with placeholders until known', () => {
  assert.equal(code('python', 'Install the Python SDK'),
    'pip install https://github.com/Youdahe123/youdaheDB/releases/download/v0.1.3/youdahedb-0.1.3-py3-none-any.whl');
  assert.equal(T.fill(chapter('node').blocks[0].text, { port: '1', version: '9.8.7' }),
    'npm install https://github.com/Youdahe123/youdaheDB/releases/download/v9.8.7/youdahedb-9.8.7.tgz');
  assert.equal(T.fill('Client.desktop({PORT}) v{VERSION}', {}), 'Client.desktop(PORT) v' + T.VERSION_FALLBACK);
  // the fallback version is the app's
  assert.equal(T.VERSION_FALLBACK, conf.version);
  assert.equal(T.portOf('127.0.0.1:61234'), '61234');
  assert.equal(T.portOf(null), null);
  // no placeholder survives anywhere a chapter shows or copies
  T.CHAPTERS.forEach(c => {
    c.blocks.map(b => b.text).concat(c.about || [])
      .forEach(s => assert.doesNotMatch(T.fill(s, vars), /\{PORT\}|\{VERSION\}|\bPORT\b/));
  });
  // highlighting keeps the text and marks the API names
  const py = code('python', 'Save this as hello.py');
  const toks = T.tokens(py, 'py');
  assert.equal(toks.map(t => t.t).join(''), py);
  assert.ok(toks.some(t => t.t === 'Client' && t.c === 'l'));
  assert.ok(toks.some(t => t.t === 'upsert' && t.c === 'p'));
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

test('the view is wired: nav, ⌘K, the walkthrough link, a native video, no inline styles', () => {
  const html = ui('index.html'), app = ui('app.js'), intro = ui('intro.js'), js = ui('tutorial.js');
  assert.match(html, /<button data-view="tutorial"/);
  assert.match(html, /id="v-tutorial"/);
  assert.match(html, /Connect your project to youdaheDB/);
  assert.match(html, /<script src="tutorial\.js"><\/script>\s*<script src="app\.js">/);
  assert.doesNotMatch(html.split('id="v-tutorial"')[1].split('<div class="panel">')[0], /\sstyle=/);
  assert.match(app, /var ORDER = \[[^\]]*'tutorial'\]/);
  assert.match(app, /label: 'Open tutorial'/);
  assert.match(intro, /view: 'tutorial', at: '#tu-player'/);
  assert.match(html, /id="tu-player"/);
  // the player is the browser's own, with captions on by default
  assert.match(js, /h\('video'\)/);
  assert.match(js, /video\.controls = true/);
  assert.match(js, /video\.preload = 'metadata'/);
  assert.match(js, /setAttribute\('playsinline', ''\)/);
  assert.match(js, /tr\.kind = 'captions'; tr\.srclang = 'en'; tr\.label = 'English'; tr\.default = true/);
  assert.match(ui('tutorial.css'), /::cue\{/);
  // the scripted player is gone
  assert.doesNotMatch(html + js + ui('tutorial.css'), /tu-stage|tu-bar|tu-scrub|tu-caret|requestAnimationFrame/);
  // the check reads the document with the existing command, no new Rust
  assert.match(js, /invoke\('db_get', \{ coll: 'tutorial', id: 'hello' \}\)/);
  assert.match(readFileSync(join(__dirname, '../src-tauri/src/main.rs'), 'utf8'), /generate_handler!\[[^\]]*\bdb_get,/);
});

test('the samples and copy need no port; the videos get one line saying so', () => {
  // nothing to copy carries a port, known or not
  T.CHAPTERS.forEach(c => c.blocks.forEach(b => {
    assert.doesNotMatch(b.text, /\{PORT\}/, c.id + ': ' + b.label);
    assert.doesNotMatch(T.fill(b.text, vars), /54321/, c.id + ': ' + b.label);
  }));
  assert.equal(T.VIDEO_NOTE, 'Your version doesn’t need the port anymore.');
  const js = ui('tutorial.js');
  assert.match(js, /box\.append\(h\('p', 'tu-vnote', VIDEO_NOTE\)\)/);
  // the captions, the screen and the intro no longer send anyone to Status for a port
  const tutorial = ui('index.html').split('id="v-tutorial"')[1];
  for (const [name, text] of [
    ['python.vtt', ui('tutorial/python.vtt')], ['typescript.vtt', ui('tutorial/typescript.vtt')],
    ['tutorial.js', js], ['index.html tutorial view', tutorial], ['intro.js', ui('intro.js')]
  ]) {
    assert.doesNotMatch(text, /port[^.\n]*Status|Client\.desktop\(PORT\)/, name);
  }
  assert.doesNotMatch(tutorial, /tu-port-note/);
});
