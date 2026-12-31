/* The parts of youdaheDB shown on the docs map: what each one is, how it works
   and a drawing of it. docs-map.js draws the map and opens these.
   Keep this in step with the code: docs/architecture.md says how. */
(function(){
'use strict';
const esc = s => String(s).replace(/[&<>"]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));

/* ── drawing helpers. Colour means one thing: mem = in memory, disk = on
   disk, hot = the point of the drawing, bad = lost or refused, plan = not
   built yet. ── */
const T = (x, y, s, c = '', a = 'start') => `<text x="${x}" y="${y}" class="t ${c}" text-anchor="${a}">${esc(s)}</text>`;
const B = (x, y, w, h, t, sub = '', c = '') => {
  const subs = sub ? sub.split('\n') : [], n = subs.length;
  let ty = y + h / 2 + 5 - n * 8.5;
  let out = `<rect x="${x}" y="${y}" width="${w}" height="${h}" class="b ${c}"/>` + T(x + w / 2, ty, t, 'h', 'middle');
  subs.forEach((s, i) => { out += T(x + w / 2, ty + 18 + i * 16, s, 's', 'middle'); });
  return out;
};
const F = (x, y, w, h, t, c = '') => `<rect x="${x}" y="${y}" width="${w}" height="${h}" class="f ${c}"/>` + T(x + 12, y + 19, t, 'l');
/* an arrow through the points; its label sits on the longest stretch */
const A = (pts, label = '', o = {}) => {
  const p = pts.trim().split(/\s+/).map(q => q.split(',').map(Number));
  let best = 0, at = 0;
  for (let i = 0; i + 1 < p.length; i++) {
    const d = Math.abs(p[i][0] - p[i + 1][0]) + Math.abs(p[i][1] - p[i + 1][1]);
    if (d > best) { best = d; at = i; }
  }
  const [a, b] = [p[at], p[at + 1]], mx = (a[0] + b[0]) / 2, my = (a[1] + b[1]) / 2, flat = Math.abs(a[1] - b[1]) < 2;
  let s = `<polyline points="${pts}" class="a ${o.c || ''}" ${o.none ? '' : `marker-end="url(#${o.c === 'bad' ? 'mb' : 'ma'})"`}/>`;
  if (label) s += flat ? T(mx + (o.dx || 0), my - 8 + (o.dy || 0), label, 's', 'middle')
                       : T(mx + 9 + (o.dx || 0), my + 4 + (o.dy || 0), label, 's', o.a || 'start');
  return s;
};
/* a row of cells: how bytes sit next to each other */
const C = (x, y, h, cells) => cells.map(([t, w, c, under]) => {
  const s = `<rect x="${x}" y="${y}" width="${w}" height="${h}" class="b ${c || ''}"/>` + T(x + w / 2, y + h / 2 + 4, t, 'm', 'middle') +
    (under ? T(x + w / 2, y + h + 17, under, 's', 'middle') : '');
  x += w; return s;
}).join('');
const dot = (x, y, r, t, c = '') => `<circle cx="${x}" cy="${y}" r="${r}" class="b ${c}"/>` + T(x, y + 5, t, 'h', 'middle');

const src = f => ['src/' + f, 'https://github.com/Youdahe123/youdaheDB/blob/main/src/' + f];
const doc = f => ['docs/' + f, 'https://github.com/Youdahe123/youdaheDB/blob/main/docs/' + f];
const issue = n => ['issue #' + n, 'https://github.com/Youdahe123/youdaheDB/issues/' + n];

/* ───────────────────────── what runs on it ─────────────────────────
   Programs that exist in this repository. Don't add a user, a customer or a
   project here unless it's real and they said yes. */
const run = (rows, note) => {
  let out = '';
  rows.forEach(([t, sub, c], i) => { const x = 20 + i * (920 / rows.length), w = 920 / rows.length - 36; out += B(x, 50, w, 92, t, sub, c) + (i ? A(`${x - 36},96 ${x},96`) : ''); });
  return out + (note ? T(20, 190, note, 'l') : '');
};
const ex = f => [f, 'https://github.com/Youdahe123/youdaheDB/blob/main/' + f];
const jobs = {
  bench: { name: 'Benchmark', status: 'example', layer: 'What runs on it', tag: 'the same workload, any number of times',
    line: 'Hammers the engine with a mix of reads and writes, and can aim the same work at Redis.',
    h: 210, cap: 'It calls the engine directly, with no server or network in between, so it measures storage and nothing else.',
    draw: () => run([['Seeded workload', 'same keys every run'], ['Engine', 'put and get', 'hot'], ['Log, then memory', 'an fsync per write', 'disk'], ['Report', 'speed and slowest 1%']], 'every write waits for the disk, as it would for you'),
    code: 'cargo run --release --bin bench -- --ops 100000 --keys 10000 --read-pct 90 --dist zipfian', codeName: 'Run it',
    steps: ['A seed picks the keys and values, so two runs do exactly the same work.', 'Reads and writes go straight to the engine.', 'It reports operations per second, and how long the slowest ones took.'],
    why: 'The mix matters more than the headline number. Mostly reads is fast because memory answers. Mostly writes is held to the speed of the disk.',
    nums: [['Half reads', '610 a second'], ['95% reads, popular keys', '6,254 a second'], ['Measured with', 'one client, on an M5 MacBook Air']], links: [ex('src/bin/bench.rs'), ex('docs/contention.md')] },
  crash: { name: 'Crash test', status: 'tested', layer: 'What runs on it', tag: 'kill -9, over and over',
    line: 'Writes as fast as it can, gets killed halfway, and then has to prove nothing it promised is missing.',
    h: 210, cap: 'The parent only trusts what the child printed after an OK. Every one of those has to be there afterwards.',
    draw: () => run([['Writer', 'a real process'], ['put, OK, print', 'again and again', 'hot'], ['kill -9', 'no warning', 'bad'], ['Open again', 'replay the log', 'disk'], ['Check', 'every OK is there']], 'nothing in this path gets to shut down cleanly'),
    code: 'cargo test --release --test crash_recovery', codeName: 'Run it',
    steps: ['A child process writes keys and prints each one after the engine says OK.', 'The test kills it at some moment it can’t prepare for.', 'It opens the folder again and looks for every key that was printed.'],
    why: 'A database’s one unbreakable promise is that OK means saved. Tests that shut down politely never check it.',
    nums: [['Runs', 'on every change'], ['Also done for', 'graphs']], links: [ex('tests/crash_recovery.rs'), ex('src/bin/crash_writer.rs')] },
  desk: { name: 'Local projects', status: 'run', layer: 'What runs on it', tag: 'a database per project, on your laptop',
    line: 'Make a project in the desktop app and you have a database: a folder of your own, with a server looking after it.',
    h: 210, cap: 'There’s no account and no cloud in this path. The data never leaves the folder.',
    draw: () => run([['New project', 'type a name'], ['Bundled server', '127.0.0.1 only', 'hot'], ['Your folder', 'log and files', 'disk'], ['Your code', 'Client.desktop()']], 'your own programs can use the same project while the app is open'),
    code: 'const db = Client.desktop();\nawait db.upsert("people", "ada", { name: "Ada", age: 32 });', codeName: 'From your own code',
    steps: ['Create a project, and the app starts a server for its folder.', 'Browse and edit documents, or write SQL.', 'Connect your own code to the same server with one line.'],
    why: 'Trying a database shouldn’t begin with installing a server and editing a config file.',
    nums: [['Runs on', 'Mac, Windows, Linux'], ['Needs', 'nothing else installed']], links: [ex('app/README.md')] },
  friends: { name: 'Friend graph', status: 'example', layer: 'What runs on it', tag: 'who knows who, two hops out',
    line: 'The example from the app’s guide: people as nodes, “knows” as edges, and a question a table is bad at.',
    h: 250, cap: 'Bob is one hop from Ada and Cleo is two. Each hop is one read, because a person’s edges are stored side by side.',
    draw: () => dot(90, 110, 38, 'ada', 'hot') + dot(330, 110, 38, 'bob') + dot(570, 110, 38, 'cleo') + A('128,110 292,110', 'knows') + A('368,110 532,110', 'knows') + T(330, 185, 'hop 1', 's', 'middle') + T(570, 185, 'hop 2', 's', 'middle') + T(90, 185, 'start', 's', 'middle') + B(680, 60, 260, 100, 'Answer', 'bob, by ada\ncleo, by ada and bob', 'mem') + A('608,110 680,110'),
    steps: ['Save the people as nodes in a graph called friends.', 'Join them with edges labelled knows.', 'Ask what’s within two hops of Ada, and get each person with the path that led there.'],
    why: 'In tables, every extra hop is another join. Here it’s another short read from where the last one ended.',
    nums: [['Hops', 'up to 16'], ['Follow edges', 'out, in or both']], links: [ex('app/README.md'), ex('docs/graph.md')] },
  backend: { name: 'App backend', status: 'example', layer: 'What runs on it', tag: 'Node or Python, with SQL',
    line: 'The first program most people write: make a table, save a person, ask for everyone over 18.',
    h: 210, cap: 'The table is a collection of documents, so SQL and the document calls see the same data.',
    draw: () => run([['Your code', 'Node or Python'], ['CREATE TABLE', 'people'], ['upsert ada', 'one document', 'hot'], ['SELECT', 'age >= 18', 'mem'], ['Rows', '{name, age}']], 'the 18 travels apart from the SQL, so input can’t become a command'),
    codeName: 'examples/node/main.ts', code: 'await db.sql("CREATE TABLE IF NOT EXISTS people (id TEXT PRIMARY KEY, name TEXT, age INTEGER)");\nawait db.upsert("people", "ada", { name: "Ada", age: 32 });\nconst result = await db.sql(\n  "SELECT name, age FROM people WHERE age >= ? ORDER BY age DESC LIMIT 10",\n  [18],\n);',
    steps: ['The client connects, and agrees on a protocol version with the server.', 'The upsert is on disk before the call returns.', 'The SELECT reads the collection and sends back at most ten rows.'],
    why: 'It’s the same program in both languages, so you can compare them line by line.',
    nums: [['Languages', 'TypeScript, Python'], ['Lines of SQL', 'two']], links: [ex('examples/node/main.ts'), ex('examples/python/main.py')] },
  agent: { name: 'Agent memory', status: 'run', layer: 'What runs on it', tag: 'Claude and other MCP agents',
    line: 'An agent can look things up in your database, follow connections, and write only if you let it.',
    h: 210, cap: 'The agent asks in tool calls. Writing is off until you turn it on.',
    draw: () => run([['Agent', 'Claude, Cursor, …'], ['youdahedb-mcp', '11 read tools', 'hot'], ['--allow-writes', '10 more, off', 'bad'], ['Server', 'checks the user'], ['Your data', 'documents, graphs', 'disk']], 'a user that is read-only on the server stays read-only, whatever the agent asks'),
    code: '"mcpServers": {\n  "youdahedb": {\n    "command": "/usr/local/bin/youdahedb-mcp",\n    "args": ["--addr", "127.0.0.1:7878", "--user", "agent", "--password-file", "/Users/you/.youdahedb/agent.pw"]\n  }\n}', codeName: 'In the agent’s config',
    steps: ['The agent starts youdahedb-mcp and reads the list of tools.', 'It finds documents, then follows edges between them.', 'What it learns can go back in as documents, if you allowed writes.'],
    why: 'Documents hold what an agent knows, and a graph holds how those things relate. Here they’re in one place, behind one set of permissions.',
    nums: [['Tools', '11 read, 10 write'], ['Largest answer', '64 KiB unless you raise it']], links: [ex('docs/mcp.md'), ex('src/mcp.rs')] }
};

const P = {};

/* ───────────────────────── clients ───────────────────────── */
P.app = { name: 'Desktop app', status: 'run', layer: 'Clients', tag: 'browse, query, edit',
  line: 'A window onto a database, with the server built in. Open it and you have a running youdaheDB.',
  h: 400, cap: 'The window can only talk to the app’s own Rust side, which does everything else.',
  draw: () => F(20, 20, 640, 350, 'youdaheDB.app') +
    B(50, 70, 220, 90, 'Window', 'HTML and JavaScript') + B(410, 70, 220, 90, 'Rust side', 'Tauri commands', 'hot') +
    B(410, 240, 220, 100, 'Bundled server', 'youdahedb-server\n127.0.0.1 only') + B(50, 240, 220, 100, 'Project list', 'local folders and\nsaved servers', 'disk') +
    B(720, 70, 210, 90, 'Remote server', 'one you saved') + B(720, 240, 210, 100, 'Data folder', 'one per local project', 'disk') +
    A('270,115 410,115', 'commands') + A('520,160 520,240', 'wire protocol') + A('630,115 720,115', 'TCP') +
    A('630,290 720,290', 'files') + A('410,140 340,140 340,290 270,290', 'reads', {dx: -52}),
  steps: ['The app starts the bundled server on your own machine, on a private loopback port.',
    'Each click becomes a command to the Rust side, which sends it over the same protocol every client uses.',
    'Close the app and the data stays in your project folder, readable by the standalone server too.'],
  why: 'The window has no network access of its own. If a page inside it were ever tricked, it still couldn’t reach the internet.',
  nums: [['Built with', 'Tauri'], ['Runs on', 'Mac, Windows, Linux']], links: [['app/README.md', 'https://github.com/Youdahe123/youdaheDB/blob/main/app/README.md'], issue(140)] };

P.clients = { name: 'SDKs and CLI', status: 'run', layer: 'Clients', tag: 'Rust, Python, TypeScript',
  line: 'Libraries that speak to the server from your code, and a command line for everything else.',
  h: 390, cap: 'A dropped connection is retried on a new one. The question that matters is whether the write already happened.',
  draw: () => [['Rust', 'src/client'], ['Python', 'sdk/python'], ['TypeScript', 'sdk/node'], ['CLI', 'youdahedb-cli']].map(([t, s], i) =>
      B(20, 30 + i * 85, 180, 65, t, s) + A(`200,${62 + i * 85} 290,${62 + i * 85}`)).join('') +
    B(290, 30, 200, 320, 'The same rules', 'typed errors\n\nretry with backoff\n\nconnection pool\n\none protocol', 'hot') +
    B(740, 30, 200, 320, 'youdahedb-server', '127.0.0.1:7878') +
    A('490,90 740,90', 'request') + A('740,150 490,150', 'answer lost', {c: 'bad'}) + A('490,220 740,220', 'try again, new connection') + A('740,290 490,290', 'OK'),
  steps: ['Connect, agree on a protocol version, and log in if the server has users.',
    'If the network fails or the server says it’s busy, wait a random, growing time and try again on a new connection.',
    'Give up after a few tries with an error that says what kind of problem it was.'],
  why: 'Most writes end up the same when repeated, so they are retried. The catch: a repeated write can overwrite a newer value that someone else wrote in between. Inserts and SQL are sent once, because a second try could give a different answer.',
  nums: [['Tries', 'Rust 5, Python and TypeScript 3'], ['CLI output', 'text or JSON'], ['Checked by', 'one shared test script']], links: [src('client.rs'), ['sdk/', 'https://github.com/Youdahe123/youdaheDB/tree/main/sdk'], issue(20)] };

P.mcp = { name: 'AI agents (MCP)', status: 'run', layer: 'Clients', tag: '21 tools, read-only first',
  line: 'Lets Claude and other agents use the database as a set of tools, with limits you control.',
  h: 390, cap: 'A write has to pass two locks, and the second one is on the server.',
  draw: () => B(20, 140, 160, 100, 'Agent', 'Claude Code,\nDesktop, others') + F(250, 40, 330, 310, 'youdahedb-mcp') +
    B(280, 80, 270, 66, '11 read tools', 'find, traverse, get …') + B(280, 166, 270, 66, '10 write tools', 'off until --allow-writes', 'bad') +
    B(280, 252, 270, 66, 'Result cap', '64 KiB unless you raise it', 'hot') +
    B(720, 140, 220, 100, 'Server', 'checks the user again:\nread-only means read-only') +
    A('180,190 250,190', 'stdio') + A('580,190 720,190', 'as one user'),
  steps: ['The agent starts youdahedb-mcp as a child process and asks what tools it has.',
    'Each tool call becomes an ordinary request, logged in as a user you made for the agent.',
    'Answers are cut at the cap, so an agent can’t pull the whole database into its context.'],
  why: 'Agents get things wrong. Making it read-only on the server means a mistake, or a bad prompt, can’t change your data.',
  nums: [['Tools', '11 read, 10 write'], ['Transport', 'JSON-RPC over stdio']], links: [doc('mcp.md'), src('mcp.rs'), issue(129)] };

/* ───────────────────────── server ───────────────────────── */
P.wire = { name: 'Wire protocol', status: 'run', layer: 'Server', tag: 'binary, with a version',
  line: 'The language clients and the server speak: small binary messages, each with its length up front.',
  h: 500, cap: 'Every message in both directions has this shape. The id is how an answer finds its question.',
  draw: () => T(20, 34, 'one frame', 'l') + C(20, 48, 56, [['len', 130, '', '4 bytes'], ['kind', 90, 'hot', '1'], ['flags', 90, '', '1, always 0'], ['id', 130, '', '4'], ['body', 480, 'mem', 'strings with their own lengths, up to about 4 MiB']]) +
    T(20, 184, 'several requests can be on the way at once', 'l') + B(20, 200, 150, 150, 'Client') + B(790, 200, 150, 150, 'Server') +
    A('170,225 790,225', 'PUT  id 7') + A('170,260 790,260', 'GET  id 8') + A('790,300 170,300', 'OK  id 7') + A('790,335 170,335', 'VALUE  id 8') +
    T(20, 394, 'the body of a batch: many writes, one answer (version 4, after 0.1.9)', 'l') + C(20, 408, 56, [['count', 100, '', '4 bytes'], ['put greeting', 200, 'mem', 'a key'], ['upsert people/ada', 220, 'mem', 'a document'], ['delete people/bob', 220, 'mem', 'a document'], ['…', 180, 'mem', 'up to 10,000']]),
  steps: ['The first message says which versions the client speaks. The server picks the newest one both know.',
    'Requests can be sent back to back without waiting. Answers come in the same order.',
    'A length over the limit is refused before any memory is set aside for it.',
    'A batch is saved with one fsync, all of it or none. If one write in it is bad, the error names it and nothing is written. It needs version 4, which ships after 0.1.9.'],
  why: 'The version is agreed first because adding one later, once people have clients, breaks them.',
  nums: [['Versions', '1 to 4; release 0.1.9 speaks 1 to 3'], ['Largest key', '64 KiB'], ['Largest value', '4 MiB'], ['Largest batch', '10,000 writes, about 4 MiB'], ['Before login', '4 KiB per message']], links: [doc('protocol.md'), src('wire.rs'), src('docs/batch.rs'), issue(19), issue(212)] };

P.server = { name: 'TCP server', status: 'run', layer: 'Server', tag: 'one thread per connection',
  line: 'Accepts connections and answers each one’s requests in order, without letting any of them hog the machine.',
  h: 400, cap: 'Connections share a memory budget, and a slow client never holds the database lock.',
  draw: () => [0, 1, 2].map(i => B(20, 40 + i * 110, 130, 74, 'Client ' + 'ABC'[i]) + B(250, 40 + i * 110, 210, 74, 'Thread ' + 'ABC'[i], ['reads a frame', 'collects a scan page', 'writes to a slow client'][i], i === 2 ? 'bad' : '') + A(`150,${77 + i * 110} 250,${77 + i * 110}`)).join('') +
    B(560, 40, 380, 94, 'Shared memory budget', '512 MiB for all requests and scan pages', 'mem') + B(560, 220, 380, 134, 'Engine', 'lock held while a page is collected,\nlet go before it is sent', 'hot') +
    A('460,65 560,65', 'reserve') + A('460,187 510,187 510,260 560,260') + A('460,310 560,310', 'no lock', {c: 'bad', dy: 26}),
  steps: ['A new connection gets its own thread and five seconds to say hello.',
    'Before reading a large message, the thread reserves room in the shared budget.',
    'Every read and write has a deadline, so sending one byte a minute can’t hold a connection open.',
    'On shutdown, requests in progress get a second to finish.'],
  why: 'The server only listens on your own machine by default, because traffic isn’t encrypted yet.',
  nums: [['Connections', '256 at once'], ['Idle limit', '5 minutes'], ['Address', '127.0.0.1:7878']], links: [src('server.rs'), doc('config.md'), issue(19)] };

P.login = { name: 'Login', status: 'run', layer: 'Server', tag: 'SCRAM-SHA-256',
  line: 'Proves you know the password without ever sending it, using the same method as Postgres.',
  h: 430, cap: 'Both sides prove themselves. A fake server can’t produce the last message.',
  draw: () => B(20, 20, 200, 50, 'Client', '', 'hot') + B(740, 20, 200, 50, 'Server', '', 'hot') + A('120,70 120,410', '', {none: 1}) + A('840,70 840,410', '', {none: 1}) +
    A('120,120 840,120', 'my name, and a random number') + A('840,180 120,180', 'your salt, and my random number added to yours') +
    A('120,250 840,250', 'proof: only someone with the password can compute this') + A('840,320 120,320', 'my signature: only the real server has this') + A('840,385 120,385', 'WELCOME') +
    T(480, 212, '(the client works through 100,000 rounds of hashing)', 's', 'middle'),
  steps: ['The users file holds values that can check a password but can’t be turned back into it.',
    'An unknown name gets a made-up salt, the same one every time, so nobody can tell which names exist.',
    'Any failure gets the same answer after one second.'],
  why: 'The server refuses to start if other people on the machine can read the users file.',
  nums: [['Hash rounds', '100,000'], ['Logging in at once', '64, or 8 per address'], ['Time limit', '5 seconds']], links: [src('scram.rs'), src('users.rs'), src('crypto.rs'), issue(117)] };

/* ───────────────────────── data models ───────────────────────── */
P.docs = { name: 'Documents', status: 'run', layer: 'Data models', tag: 'JSON in collections',
  line: 'Stores JSON objects by collection and id. Underneath, each one is a single key.',
  h: 380, cap: 'The collection name is the front of the key, so listing a collection is reading one stretch of sorted keys.',
  draw: () => B(20, 40, 270, 130, 'people / ada', '{"name": "Ada",\n "city": "London"}', 'hot') + A('290,105 400,105', 'becomes') +
    T(400, 34, 'sorted keys in the engine', 'l') + C(400, 48, 40, [['\\0c\\0people', 270], ['{}', 270]]) + C(400, 88, 40, [['\\0d\\0people\\0ada', 270, 'hot'], ['{"name":"Ada",…}', 270, 'hot']]) + C(400, 128, 40, [['\\0d\\0people\\0bob', 270], ['{"name":"Bob",…}', 270]]) + C(400, 168, 40, [['\\0d\\0places\\0paris', 270], ['{…}', 270]]) +
    T(20, 246, 'two people editing one document', 'l') + B(20, 262, 270, 38, 'Patch A') + B(20, 310, 270, 38, 'Patch B') + B(500, 262, 440, 86, 'The same one of 64 locks', 'B reads only after A has written', 'mem') + A('290,281 500,281', 'first') + A('290,329 500,329', 'waits its turn'),
  steps: ['Check that the text is a valid JSON object, and store it in one tidy form.',
    'Take the lock chosen by this document’s name, so two edits can’t trample each other.',
    'Read, change and write as one batch: the document and its index entries land together or not at all.'],
  why: 'Keys that start with a zero byte are reserved, so documents can never collide with your own key-value data.',
  nums: [['Largest document', '4 MiB'], ['Id', '1 to 512 bytes'], ['Locks', '64']], links: [src('docs.rs'), src('json.rs'), issue(127)] };

P.indexes = { name: 'Indexes', status: 'run', layer: 'Data models', tag: 'find by any field',
  line: 'Keeps a second, sorted list of a field’s values, so finding by that field doesn’t read every document.',
  h: 400, cap: 'Values are encoded so that sorting the text sorts the numbers. A range becomes one stretch of keys.',
  draw: () => T(20, 34, 'documents', 'l') + [['ada', 'age 36'], ['bob', 'age 9'], ['cy', 'age 41'], ['dee', 'age 36']].map(([a, b], i) => C(20, 48 + i * 48, 40, [[a, 90], [b, 130]])).join('') +
    T(420, 34, 'index on age, sorted by value and then id', 'l') + [['9', 'bob'], ['36', 'ada'], ['36', 'dee'], ['41', 'cy']].map(([a, b], i) => C(420, 48 + i * 48, 40, [['age ' + a, 130, i === 1 || i === 2 ? 'hot' : ''], [b, 110, i === 1 || i === 2 ? 'hot' : '']])).join('') +
    A('240,140 420,140', 'one batch per write') + B(730, 96, 210, 88, 'age = 36', 'reads 2 rows, not 4', 'hot') + A('730,140 660,140') +
    T(20, 288, 'adding an index to a collection that already has data', 'l') + B(20, 304, 240, 70, 'building', 'a background thread') + B(350, 304, 240, 70, 'ready', 'can answer finds') + B(680, 304, 260, 70, 'dropping', 'cleaned up in the background') + A('260,339 350,339', 'caught up') + A('590,339 680,339', 'drop'),
  steps: ['Each write updates the document and its index entries in the same batch.',
    'A find jumps to the first matching entry and reads forward until the value stops matching.',
    'It then re-checks each document, because very long values are shortened in the index.'],
  why: 'Each index gets a new number. An old index that’s still being cleaned up can’t mix with a new one on the same field.',
  nums: [['Works on', 'text, numbers, true/false, null'], ['Entries per document', 'up to 2,000']], links: [src('docs/index.rs'), src('docs/enc.rs'), issue(128)] };

P.sql = { name: 'SQL', status: 'run', layer: 'Data models', tag: 'a small dialect',
  line: 'Everyday SQL over your collections: create, insert, select, update and delete.',
  h: 450, cap: 'A table is a collection. SELECT reads through all of it today; it doesn’t use indexes yet.',
  draw: () => B(20, 40, 400, 80, 'SELECT id, name FROM people', 'WHERE age >= ? ORDER BY age LIMIT 10', 'hot') +
    ['Parse', 'Bind values', 'Scan', 'Filter and sort', 'JSON rows'].map((t, i) => B(20 + i * 188, 200, 168, 90, t, ['at most 64 KiB', 'never as code', 'the collection', 'keeps LIMIT rows', 'and how many read'][i], i === 2 ? 'disk' : '') + (i ? A(`${i * 188},245 ${20 + i * 188},245`) : '')).join('') +
    A('104,120 104,200', 'one statement') +
    T(20, 340, 'inside the scan, when the client closes the connection (after 0.1.9)', 'l') + C(20, 354, 50, [['still there?', 130, '', 'yes'], ['page 1', 190, 'disk', 'up to 256 rows'], ['still there?', 130, '', 'yes'], ['page 2', 190, 'disk', 'client closes here'], ['still there?', 130, 'hot', 'no: stop'], ['page 3', 150, 'bad', 'never read']]),
  steps: ['Values go in separately from the statement, so text from a user can’t turn into SQL.',
    'The scan reads the collection in pages and keeps only the best rows it needs.',
    'The answer says how many rows were read, so a slow query is easy to spot.',
    'A syntax error says where it is, like “line 1, column 8”. After 0.1.9, so does any other error about one place, such as an unknown column.',
    'After 0.1.9, closing the connection stops a running SELECT before its next page. A page that has to cross many recently deleted rows can’t be interrupted. Writes always finish.'],
  why: 'No joins, totals or transactions yet. For large collections, use an index through the SDK’s find.',
  nums: [['Rows returned', 'up to 1,000'], ['Rows read', 'up to 1 million'], ['Result', 'up to 4 MiB']], links: [doc('sql.md'), src('docs/sql.rs'), issue(135)] };

P.graph = { name: 'Graph', status: 'run', layer: 'Data models', tag: 'nodes and labelled edges',
  line: 'Things and how they relate. Every edge is stored twice, so you can follow it from either end.',
  h: 390, cap: 'One edge, two keys, written together. “Who does Ada follow” and “who follows Bob” are each one short read.',
  draw: () => dot(110, 110, 44, 'ada', 'hot') + dot(390, 110, 44, 'bob', 'hot') + A('154,110 346,110', 'FOLLOWS, since 2020') +
    B(540, 50, 180, 50, 'ada’s list out') + B(540, 125, 180, 50, 'bob’s list in') + B(780, 50, 160, 125, 'One batch', 'both or neither', 'mem') + A('720,75 780,75') + A('720,150 780,150') +
    T(20, 226, 'the keys', 'l') + C(20, 240, 46, [['\\0ge', 90, 'disk', 'out'], ['social', 150, '', 'graph'], ['ada', 130, 'hot', 'from'], ['FOLLOWS', 150, '', 'label'], ['bob', 130, '', 'to'], ['{"since":2020}', 270, '', 'properties']]) +
    C(20, 316, 46, [['\\0gr', 90, 'disk', 'in'], ['social', 150, '', 'graph'], ['bob', 130, 'hot', 'to'], ['FOLLOWS', 150, '', 'label'], ['ada', 130, '', 'from'], ['empty', 270, '', '']]),
  steps: ['Adding an edge locks both ends and checks that both nodes exist.',
    'Both keys go in one batch, so a crash can’t leave half an edge.',
    'Removing a node also removes every edge that names it, in the same batch.'],
  why: 'A node’s edges sit next to each other on disk. Reading neighbours is one read forward, not a search per edge.',
  nums: [['Node id', '1 to 512 bytes'], ['Remove at once', 'about 100,000 edges']], links: [doc('graph.md'), src('graph.rs'), issue(97)] };

P.traverse = { name: 'Traversals', status: 'run', layer: 'Data models', tag: 'up to 16 hops',
  line: 'Walks outward from one node, hop by hop, with a hard limit on how much work it may do.',
  h: 380, cap: 'Two hops from ada. Each result carries the path that found it, and the walk counts everything it reads.',
  draw: () => dot(90, 170, 36, 'ada', 'hot') + [[340, 70, 'bob'], [340, 170, 'cy'], [340, 270, 'dee']].map(([x, y, t]) => dot(x, y, 32, t, 'mem') + A(`126,170 ${x - 34},${y}`)).join('') +
    [[590, 70, 'eve'], [590, 220, 'fay']].map(([x, y, t]) => dot(x, y, 32, t, 'disk')).join('') + A('372,70 556,70') + A('372,170 558,212') + A('372,270 558,228', '') + 
    T(340, 350, 'hop 1', 'l', 'middle') + T(590, 350, 'hop 2', 'l', 'middle') + T(90, 350, 'start', 'l', 'middle') +
    B(720, 40, 220, 270, 'Budget', 'edges read\n100,000\n\nresults\n1,000\n\ntime\n2 seconds'),
  steps: ['Each hop can pick a direction, a label, or both.',
    'Match a pattern of exact hops, or collect everything within reach, each node once.',
    'When a limit is hit, you get what was found so far, marked as cut short, with the reason.'],
  why: 'It reads a page of edges at a time and lets go of the lock in between, so a long walk never blocks writers. The price: it isn’t a frozen picture of one moment.',
  nums: [['Hops', '1 to 16'], ['Edge limit', 'up to 1 million'], ['Time limit', 'up to 60 seconds']], links: [src('graph/traverse.rs'), doc('graph.md'), issue(99)] };

/* ───────────────────────── engine ───────────────────────── */
P.commit = { name: 'Group commit', status: 'run', layer: 'Engine', tag: 'many writes, one fsync',
  line: 'Writers that arrive together share one trip to the disk, the slowest step there is.',
  h: 390, cap: 'While one group is on its way to disk, the next one is already forming. Nobody waits on purpose.',
  draw: () => ['A', 'B', 'C', 'D'].map((t, i) => B(20, 30 + i * 62, 120, 48, 'Writer ' + t, '', i === 0 ? 'hot' : '') + A(`140,${54 + i * 62} 210,${54 + i * 62}`)).join('') +
    B(210, 30, 170, 234, 'Queue', 'the first one in\nleads the group', 'mem') + A('380,147 460,147', 'all four') +
    B(460, 100, 200, 94, 'One log frame', 'one fsync', 'disk') + A('660,147 740,147') + B(740, 100, 200, 94, 'Memtable', 'then everyone gets OK', 'mem') +
    T(20, 304, 'time', 'l') + C(80, 316, 44, [['fsync: A', 200, 'disk'], ['fsync: B C D E', 240, 'disk'], ['fsync: F G', 220, 'disk'], ['…', 200]]),
  steps: ['A write joins the queue. If nobody is leading, it becomes the leader.',
    'The leader takes everything queued and writes it as one frame with one fsync.',
    'Only after that is the data added to memory, and every writer in the group hears OK.'],
  why: 'There’s no waiting window. A lone writer pays for exactly one fsync, and a crowd shares it.',
  nums: [['Group size', 'up to 512 writes or about 1 MiB'], ['If the fsync fails', 'the whole group fails']], links: [src('engine.rs'), issue(18), issue(70)] };

P.threads = { name: 'Locks and threads', status: 'run', layer: 'Engine', tag: 'slow work in the background',
  line: 'Many readers and one writer at a time, with the slow jobs moved to threads of their own.',
  h: 400, cap: 'The big lock is held for the quick steps only. Files are written and merged without it.',
  draw: () => B(20, 40, 180, 70, 'Readers', 'many at once') + B(20, 140, 180, 70, 'Group leader', 'one at a time') + B(300, 40, 250, 170, 'The tree', 'behind one lock:\nmany readers or one writer', 'hot') + A('200,75 300,75', 'shared') + A('200,175 300,175', 'alone') +
    F(640, 20, 300, 360, 'background threads') + B(670, 60, 240, 80, 'Flush', 'memory to a new file', 'disk') + B(670, 165, 240, 80, 'Compaction', 'merges files', 'disk') + B(670, 270, 240, 80, 'Index jobs', 'builds and drops indexes') +
    A('670,100 550,100', 'swap in') + A('670,190 550,190', 'swap in') +
    T(20, 276, 'a flush, by who holds the lock', 'l') + C(20, 290, 46, [['freeze', 110, 'hot', 'lock'], ['write the file', 280, 'disk', 'no lock: reads and writes go on'], ['install', 110, 'hot', 'lock']]),
  steps: ['A write that fills the memtable asks the flush thread to run and carries on.',
    'The thread freezes that memtable under the lock, then writes it out without the lock.',
    'If files pile up faster than they can be merged, writers wait. That keeps memory and reads under control.'],
  why: 'Locks are always taken in the same order, so two threads can never end up waiting for each other forever.',
  nums: [['Memory', 'two memtables at most'], ['Writers wait at', '12 unmerged files']], links: [src('engine.rs'), doc('contention.md'), issue(16), issue(17)] };

/* ───────────────────────── storage ───────────────────────── */
P.wal = { name: 'Write-ahead log', status: 'run', layer: 'Storage', tag: 'wal-000007.log',
  line: 'Every write goes to the end of this file, and is forced onto the disk, before you hear OK.',
  h: 420, cap: 'If the power goes in the middle of a frame, its checksum fails and only that frame is dropped. You were never told it was saved.',
  draw: () => T(20, 34, 'a log file', 'l') + C(20, 48, 56, [['header', 130, '', 'type and salt'], ['frame', 160, 'disk', 'acknowledged'], ['frame', 160, 'disk', 'acknowledged'], ['frame', 160, 'disk', 'acknowledged'], ['fra', 80, 'bad', 'torn'], ['', 230]]) +
    T(20, 170, 'the order that matters', 'l') + B(20, 186, 200, 76, '1. Append', 'write the bytes') + B(260, 186, 200, 76, '2. fsync', 'wait for the disk', 'hot') + B(500, 186, 200, 76, '3. Memory', 'now readers see it', 'mem') + B(740, 186, 200, 76, '4. OK', 'the promise') +
    A('220,224 260,224') + A('460,224 500,224') + A('700,224 740,224') +
    T(20, 316, 'files are retired once a flush has saved their contents elsewhere', 'l') + C(20, 332, 50, [['wal-000005', 200, 'bad', 'deleted'], ['wal-000006', 200, 'disk', 'still needed'], ['wal-000007', 200, 'hot', 'being written']]),
  steps: ['Writes are packed into a frame with a checksum over its contents and lengths.',
    'fsync returns only when the drive says the bytes are stored.',
    'If an fsync ever fails, the log refuses all writes until you reopen. After a failure, nobody can be sure what’s on the disk.'],
  why: 'The checksum mixes in a random number unique to the file. Old bytes, or a copy inside someone’s value, can’t pass for a real record.',
  nums: [['New file after', '1 MiB'], ['Turn off fsync', 'not possible']], links: [src('wal.rs'), src('record.rs'), issue(9)] };

P.memtable = { name: 'Memtable', status: 'run', layer: 'Storage', tag: 'newest data, in memory',
  line: 'The latest writes, sorted, in memory. The first place every read looks.',
  h: 380, cap: 'A full memtable is frozen and a new one takes over, so writing never stops for the file to be written.',
  draw: () => F(20, 20, 260, 330, 'active') + ['ada = 36', 'bob = deleted', 'cy = 41', 'eve = 29'].map((t, i) => C(44, 56 + i * 52, 42, [[t, 212, i === 1 ? 'bad' : 'mem']])).join('') + T(44, 288, 'takes every new write', 's') +
    A('280,180 370,180', 'full') + F(370, 20, 250, 330, 'frozen') + ['ann = 7', 'dee = 12', 'fay = 3'].map((t, i) => C(394, 56 + i * 52, 42, [[t, 202, 'mem']])).join('') + T(394, 236, 'read only', 's') +
    A('620,180 720,180', 'flush') + B(720, 110, 220, 140, 'New file in L0', 'same order,\nwritten straight through', 'disk'),
  steps: ['A lookup gives one of three answers: found, deleted, or not here.',
    'Deleting writes a marker instead of removing the key, because an older file may still hold the value.',
    '“Deleted” ends the search. Only “not here” moves on to the next layer.'],
  why: 'It’s kept sorted so that saving it is one straight walk from the first key to the last.',
  nums: [['Frozen at', '4 MiB (you can change it)'], ['In memory', 'two at most']], links: [src('memtable.rs'), issue(12), issue(22)] };

P.sstable = { name: 'SSTable file', status: 'run', layer: 'Storage', tag: 'sorted, never changed',
  line: 'A sorted file that is written once and never edited. Most of your data lives in these.',
  h: 400, cap: 'The end of the file says where to look. A lookup reads one 4 KiB block, not the whole file.',
  draw: () => T(20, 34, 'one file', 'l') + C(20, 48, 60, [['header', 90], ['block', 120, 'disk', 'ada…bob'], ['block', 120, 'hot', 'cy…eve'], ['block', 120, 'disk', 'fay…gus'], ['block', 120, 'disk', 'hal…zed'], ['index', 130, 'mem', 'first key of each'], ['filter', 110, 'mem', 'is it here?'], ['footer', 110, '', 'offsets, checksum']]) +
    A('655,48 655,20 290,20 290,48', '', {}) + T(480, 15, 'the index points at the block', 's', 'middle') +
    T(20, 190, 'one record', 'l') + C(20, 204, 56, [['check', 120, 'hot', 'of the lengths'], ['key length', 130], ['value length', 140, '', 'or “deleted”'], ['check', 120, 'hot', 'of the data'], ['key', 170, 'disk'], ['value', 240, 'disk']]) +
    B(20, 320, 920, 60, 'Written to a .tmp file, fsynced, then renamed', 'a half-written file is never mistaken for a real one'),
  steps: ['On open, only the index and the filter are kept in memory.',
    'To find a key: ask the filter, search the index, read that one block.',
    'The lengths have their own checksum. A single flipped bit there would otherwise throw off every record after it.'],
  why: 'Files that never change need no locks to read, and can’t be half-updated by a crash.',
  nums: [['Block', '4 KiB'], ['File size after a merge', 'about 2 MiB'], ['Damage', 'an error, never a guess']], links: [src('sstable.rs'), src('record.rs'), issue(6)] };

P.bloom = { name: 'Bloom filters', status: 'run', layer: 'Storage', tag: 'skip files without reading',
  line: 'A few bits per key that can say “definitely not in this file”, so most files are never touched.',
  h: 390, cap: 'One zero is proof the key was never added. All ones means “maybe”, so go and look.',
  draw: () => { const bits = '0110100110010110'; const cell = (i, c) => C(200 + i * 46, 150, 46, [[bits[i], 46, c]]);
    return B(20, 40, 150, 56, 'get "zoe"') + B(20, 252, 150, 56, 'get "ada"') + T(190, 178, 'bits in memory', 'l', 'end') +
      [...bits].map((b, i) => cell(i, i === 3 ? 'bad' : i === 4 || i === 8 || i === 13 ? 'hot' : '')).join('') +
      A('170,68 361,68 361,150') + A('170,280 407,280 407,196') + A('407,280 591,280 591,196') + A('591,280 821,280 821,196') +
      B(560, 40, 376, 56, 'a 0: not here, skip the file', '', 'bad') + A('384,150 384,110 748,110 748,96', '', {c: 'bad'}) + B(560, 316, 376, 56, 'all 1s: maybe, read one block', '', 'disk') + A('821,280 821,316'); },
  steps: ['Writing a file: hash each key to 7 positions and set those bits.',
    'Reading: hash the key the same way and check those positions.',
    'Any zero means skip. With 10 bits per key, roughly 1 miss in 100 gets a needless look.'],
  why: 'The hash must be the same forever, because the filter is saved in the file. Rust’s default hash changes on every run and would hide data you have.',
  nums: [['Bits per key', '10'], ['Positions checked', '7'], ['False “no”', 'never']], links: [src('bloom.rs'), issue(5)] };

P.levels = { name: 'Levels and compaction', status: 'run', layer: 'Storage', tag: 'L0 to L3',
  line: 'Files are merged downward in the background, which drops old versions and keeps reads short.',
  h: 440, cap: 'New files land in L0 and may overlap. From L1 down, each key can be in only one file per level.',
  draw: () => { const row = (y, n, w, gap, x0, c) => Array.from({length: n}, (_, i) => C(x0 + i * (w + gap), y, 36, [['', w, c]])).join('');
    return T(20, 52, 'L0', 'h') + T(60, 52, 'overlap', 's') + ['a … t', 'c … z', 'b … m', 'e … s'].map((t, i) => C(170 + i * 190, 30, 36, [[t, 170, 'hot']])).join('') +
      T(20, 142, 'L1', 'h') + T(60, 142, '10 MiB', 's') + row(120, 4, 150, 14, 170, 'disk') + T(20, 222, 'L2', 'h') + T(60, 222, '100 MiB', 's') + row(200, 8, 80, 12, 170, 'disk') + T(20, 302, 'L3', 'h') + T(60, 302, 'no limit', 's') + row(280, 15, 42, 8, 170, 'disk') +
      A('480,66 480,116', '4 files here: merge them down') + A('480,156 480,196', 'too big: one file moves down') + 
      T(20, 356, 'what a merge does', 'l') + C(20, 370, 44, [['ada = 36, new', 170, 'hot'], ['ada = 35, old', 170, 'bad'], ['bob: deleted', 170, 'bad'], ['cy = 41', 130, 'disk']]) + A('660,392 750,392', 'keeps') + C(750, 370, 44, [['ada = 36', 100, 'hot'], ['cy = 41', 90, 'disk']]); },
  steps: ['Four files in L0 set off a merge with the L1 files they overlap.',
    'When a level is over its size, one file moves down: the one that drags along the least data.',
    'The merge reads all inputs in order, like zipping sorted lists, and the newest version wins.'],
  why: 'A delete marker can go only when no deeper level could still hold that key. Drop it too early and the deleted value comes back.',
  nums: [['Levels', 'L0 to L3'], ['Each is', '10 times the last'], ['Writers wait at', '12 files in L0']], links: [src('lsm.rs'), src('merge.rs'), src('rate.rs'), issue(10), issue(17)] };

P.manifest = { name: 'MANIFEST', status: 'run', layer: 'Storage', tag: 'which files count',
  line: 'The list of which files are live. A file that isn’t on it doesn’t exist, whatever is in the folder.',
  h: 390, cap: 'One appended line is the moment a flush or a merge becomes real. Before it, nothing happened. After it, everything did.',
  draw: () => T(20, 34, 'MANIFEST: a log of changes', 'l') + ['add 7; log 4', 'add 8; log 5', 'rsv 9-12', 'add 9@1,10@1; del 7,8'].map((t, i) => C(20, 48 + i * 48, 40, [[t, 330, i === 3 ? 'hot' : 'disk']])).join('') +
    A('350,212 440,212', 'commits') + T(440, 34, 'files in the folder', 'l') + [['sst-000007', 'dead'], ['sst-000008', 'dead'], ['sst-000009', 'live'], ['sst-000010', 'live'], ['sst-000011', 'never listed']].map(([a, b], i) => C(440, 48 + i * 48, 40, [[a, 170, b === 'live' ? 'disk' : 'bad'], [b, 130]])).join('') +
    A('740,164 800,164') + B(800, 100, 140, 128, 'On startup', 'dead files\nare deleted') + B(20, 310, 920, 56, 'Merge output numbers are reserved first (rsv)', 'so leftovers from a crash are known to be rubbish'),
  steps: ['Write the new files and fsync them.', 'Append one line: these files in, those files out.', 'Only then delete the old files.'],
  why: 'An empty log file is fine after a crash. An empty MANIFEST would mean “no data”, so it refuses to open instead.',
  nums: [['Rewritten after', '1,000 changes'], ['Replaced by', 'a rename, all at once']], links: [src('manifest.rs'), issue(8)] };

P.recovery = { name: 'Crash recovery', status: 'run', layer: 'Storage', tag: 'back to the last OK',
  line: 'What happens when it opens after a crash: every write you were told was saved is there.',
  h: 400, cap: 'Recovery uses the same files as normal running. There’s no separate repair mode to get wrong.',
  draw: () => [['1. Lock', 'one process per folder', ''], ['2. MANIFEST', 'which files are live', 'disk'], ['3. Clean up', 'files nobody listed', 'bad'], ['4. Replay', 'the log into memory', 'mem'], ['5. Open', 'ready to serve', 'hot']].map(([t, s, c], i) => B(20 + i * 188, 40, 168, 90, t, s, c) + (i ? A(`${i * 188},85 ${20 + i * 188},85`) : '')).join('') +
    T(20, 190, 'reading the log', 'l') + C(20, 204, 56, [['frame', 150, 'disk', 'ok'], ['frame', 150, 'disk', 'ok'], ['frame', 150, 'disk', 'ok'], ['torn', 110, 'bad', 'dropped']]) + T(600, 228, 'A bad frame at the very end was a write', 's') + T(600, 246, 'nobody was told about. Drop it.', 's') +
    C(20, 306, 56, [['frame', 150, 'disk', 'ok'], ['damaged', 150, 'bad', 'stop here'], ['frame', 150, 'disk', 'ok'], ['', 110]]) + T(600, 330, 'Good frames after a bad one mean the disk', 's') + T(600, 348, 'is damaged. Refuse to open, and say so.', 's'),
  steps: ['Take a lock, so two programs can’t open the same folder.',
    'Load the live files, delete leftovers, and replay the logs that are still needed.',
    'Make a fresh copy of the newest log before trusting it, because the system may only have it in memory.',
    'If the disk itself is lost, the log is lost with it. That’s what a backup is for (after 0.1.9).'],
  why: 'It’s tested by killing a real process over and over in the middle of writes, then checking every write that got an OK.',
  nums: [['Space needed to open', 'usually about 1 MiB']], links: [src('lsm.rs'), src('wal.rs'), ['tests/', 'https://github.com/Youdahe123/youdaheDB/tree/main/tests']] };

P.backup = { name: 'Backup and restore', status: 'next', layer: 'Storage', tag: 'a checked copy of every table',
  line: 'Copies the whole database into a folder that can be checked, kept somewhere else, and turned back into a database.',
  h: 480, cap: 'The list goes in last. A folder without it was cut short, and is refused.',
  draw: () => T(20, 34, 'making one', 'l') + [['1. Flush', 'memory to a table', 'mem'], ['2. Copy', 'every table, fsynced', 'disk'], ['3. Read back', 'record by record'], ['4. Write the list', 'now it’s a backup', 'hot']].map(([t, s, c], i) => B(20 + i * 240, 48, 200, 76, t, s, c) + (i ? A(`${i * 240 - 20},86 ${20 + i * 240},86`) : '')).join('') +
    T(20, 176, 'finished', 'l') + C(20, 190, 50, [['000007.table', 150, 'disk', 'L1'], ['000009.table', 150, 'disk', 'L0'], ['BACKUP', 130, 'hot', 'sizes, SHA-256']]) +
    T(510, 176, 'cut short: refused', 'l') + C(510, 190, 50, [['000007.table', 150, 'disk', 'L1'], ['000009.table', 150, 'disk', 'L0'], ['no BACKUP', 130, 'bad', 'never written']]) +
    T(20, 316, 'restoring it, into a new or empty folder', 'l') + [['1. Check it all', 'before writing anything'], ['2. Mark it unfinished', 'the folder won’t open'], ['3. Copy the tables', 'checked again', 'disk'], ['4. Write MANIFEST', 'now it’s a database', 'hot']].map(([t, s, c], i) => B(20 + i * 240, 330, 200, 76, t, s, c) + (i ? A(`${i * 240 - 20},368 ${20 + i * 240},368`) : '')).join('') +
    T(20, 446, 'logins aren’t in a backup: keep a copy of the users file too', 'l'),
  code: 'youdahedb-server --dir ./data --backup /backups/monday\nyoudahedb-server --check-backup /backups/monday\nyoudahedb-server --dir ./restored --restore /backups/monday', codeName: 'Run it, with the server stopped',
  steps: ['Save what’s in memory to a table, and note which tables are live. A merge that replaces one leaves the file alone until the copy is done.',
    'Copy each table with its SHA-256, then read the copy back. A table that is already damaged stops the backup, so it can’t quietly replace a good one.',
    'Write the BACKUP list last. It names every table with its level, size and SHA-256.',
    'A restore checks the whole backup first. It never writes over a database.'],
  why: 'Tables never change once written, so they can be copied while the database is in use. The cost is space: replaced tables stay until the backup ends, so the database can take up to twice its size. Backing up a running server over the network, copying only what changed, and going back to a point in time aren’t built.',
  nums: [['Ships', 'after 0.1.9'], ['The command', 'needs the server stopped'], ['From Rust', 'works while the database is in use'], ['Size', 'about that of the tables'], ['Encrypted', 'no']], links: [doc('backup.md'), src('backup.rs'), issue(48)] };

P.env = { name: 'The operating system, behind one door', status: 'run', layer: 'Foundation', tag: 'files, clock, randomness, threads: swappable for a simulation',
  line: 'The engine reaches files, the clock and randomness through one small interface, so tests can replace all of it.',
  h: 390, cap: 'The same engine code runs on a real disk or on a pretend one that can lose power at any write.',
  draw: () => B(300, 20, 360, 80, 'All the engine code', 'can’t tell which one it has', 'hot') + A('400,100 400,160 220,160 220,210') + A('560,100 560,160 740,160 740,210') + T(480, 150, 'Env', 'l', 'middle') +
    B(40, 210, 360, 150, 'Real', 'your disk, your clock\nreal random numbers\nreal threads', 'disk') + B(560, 210, 360, 150, 'Simulated', 'files in memory, a fake clock\npower loss at any write\nthe same run again from one number', 'mem'),
  steps: ['A test picks a number, and everything random follows from it.',
    'It pulls the plug at write 1, then at write 2, then at write 3, and checks the data each time.',
    'A failure can be replayed exactly by using the same number.'],
  why: 'Bugs in storage show up once in a million runs. Being able to replay that one run is the difference between fixing it and guessing.',
  nums: [['Dependencies', 'none, only Rust’s standard library']], links: [src('env.rs'), src('env/mem.rs'), issue(71)] };

/* ───────────────────────── across machines ───────────────────────── */
P.pgwire = { name: 'Postgres protocol', status: 'plan', layer: 'Across machines', tag: 'psql and ORMs, unchanged',
  line: 'The plan: speak Postgres’s own protocol, so existing tools connect without knowing the difference.',
  h: 330, cap: 'Nothing here is built. It comes before a clever planner, because a simple plan people can reach beats a perfect one they can’t.',
  draw: () => ['psql', 'JDBC', 'an ORM'].map((t, i) => B(20, 40 + i * 86, 150, 64, t) + A(`170,${72 + i * 86} 260,${72 + i * 86}`, '', {c: 'plan'})).join('') +
    B(260, 40, 200, 236, 'Postgres listener', 'next to the\nnative protocol', 'plan') + A('460,158 530,158', '', {c: 'plan'}) + B(530, 100, 180, 116, 'Planner', 'picks indexes,\nEXPLAIN', 'plan') + A('710,158 780,158', '', {c: 'plan'}) + B(780, 100, 160, 116, 'Engine', 'what runs today'),
  steps: ['Today: a small SQL dialect over our own protocol.', 'Next: the Postgres protocol in front of it.', 'Then: a planner that chooses indexes by cost.'],
  why: 'Joining the tools people already use is worth more than any single feature.', nums: [['Status', 'planned']], links: [issue(57)] };

P.txn = { name: 'Transactions', status: 'plan', layer: 'Across machines', tag: 'snapshots, then many shards',
  line: 'The plan: keep several versions of each value, so a reader sees one moment while writers carry on.',
  h: 360, cap: 'Planned. Today, one batch is all-or-nothing on one machine, and long reads aren’t a frozen picture.',
  draw: () => T(20, 34, 'versions of one key, newest first', 'l') + C(20, 48, 50, [['ada @ 30 = 38', 220, 'plan'], ['ada @ 20 = 37', 220, 'plan'], ['ada @ 10 = 36', 220, 'plan']]) + B(720, 40, 220, 66, 'Reader at time 25', 'sees 37', 'plan') + A('830,106 830,130 350,130 350,98', '', {c: 'plan'}) +
    T(20, 194, 'a write that touches two shards', 'l') + B(20, 220, 190, 100, 'Coordinator', '', 'plan') + B(420, 200, 190, 60, 'Shard 1', '', 'plan') + B(420, 280, 190, 60, 'Shard 2', '', 'plan') + A('210,230 420,230', '1. ready?', {c: 'plan'}) + A('210,310 420,310', '1. ready?', {c: 'plan'}) + B(740, 220, 200, 100, '2. Commit', 'only if both said yes', 'plan') + A('610,230 680,230 680,255 740,255', '', {c: 'plan'}) + A('610,310 680,310 680,285 740,285', '', {c: 'plan'}),
  steps: ['Store a time with every value and keep the versions someone is still reading.', 'Check at commit whether anyone changed what you read.', 'Ask every shard before committing across them.'],
  why: 'This changes the file format, merging and reading all at once. It waits until crash tests can catch a mistake.', nums: [['Status', 'planned']], links: [issue(56), issue(37)] };

P.ring = { name: 'Hash ring', status: 'built', layer: 'Across machines', tag: 'which machine owns a key',
  line: 'Decides which machine a key belongs to, in a way that moves little when a machine joins or leaves.',
  h: 420, cap: 'Walk clockwise from the key to the first marker. Add a machine and only the keys just before its markers move.',
  draw: () => { const cx = 250, cy = 210, r = 150; const at = d => [cx + r * Math.sin(d * Math.PI / 180), cy - r * Math.cos(d * Math.PI / 180)];
    const marks = [[20, 'A'], [75, 'B'], [130, 'C'], [175, 'A'], [230, 'B'], [285, 'C'], [330, 'B']];
    return `<circle cx="${cx}" cy="${cy}" r="${r}" class="ring"/>` + marks.map(([d, t]) => { const [x, y] = at(d); return dot(+x.toFixed(1), +y.toFixed(1), 18, t, t === 'B' ? 'hot' : t === 'A' ? 'mem' : 'disk'); }).join('') +
      T(cx, cy - 4, 'user:123', 'h', 'middle') + T(cx, cy + 16, 'lands here', 's', 'middle') + A('290,200 382,190', '') + T(480, 60, 'machines A, B and C, several places each', 'l') +
      B(480, 80, 460, 80, '256 places per machine', 'so each gets a fair share') + B(480, 185, 460, 80, 'The same answer everywhere', 'every machine works it out alone, with a fixed hash', 'hot') + B(480, 290, 460, 80, 'Not connected yet', 'it works out owners; it doesn’t move any data', 'plan'); },
  steps: ['Hash each machine’s name 256 times to place it around the circle.', 'Hash the key and walk clockwise to the next place.', 'Ties are settled by name, so the order machines joined in doesn’t matter.'],
  why: 'With plain “hash modulo machines”, adding one machine would move almost every key.', nums: [['Status', 'built and tested, not used yet'], ['Places per machine', '256']], links: [doc('hash-ring.md'), src('hash_ring.rs'), issue(55)] };

P.raft = { name: 'Raft', status: 'wip', layer: 'Across machines', tag: 'copies that agree',
  line: 'Keeps the same log on several machines, so losing one loses nothing. Being built now.',
  h: 470, cap: 'The leader sends entries together with the one before them. A follower takes them only if that one matches.',
  draw: () => { const log = (x, y, t, c) => C(x, y, 40, t.map((v, i) => [String(v), 44, c[i] || 'disk']));
    return B(20, 30, 150, 60, 'Leader', 'term 3', 'hot') + log(200, 40, [1, 1, 2, 3, 3], []) + T(200, 28, 'the number in each box is the term it was written in', 'l') +
      B(20, 160, 150, 60, 'Follower', 'up to date') + log(200, 170, [1, 1, 2, 3, 3], []) + B(20, 260, 150, 60, 'Follower', 'wrong tail') + log(200, 270, [1, 1, 2, 2, 2], ['', '', '', 'bad', 'bad']) +
      A('310,80 310,170', 'same entries') + A('420,190 500,190 500,60 420,60', '', {}) + T(510, 130, '“saved”', 's') +
      B(560, 30, 380, 110, 'After “2”, here is “3, 3”', 'the follower checks that it has the same 2,\ncuts off what conflicts, adds, fsyncs', 'hot') + B(560, 250, 380, 80, 'A tail from an old leader is replaced', 'it was never saved on a majority', 'bad') + A('560,290 420,290', '') +
      T(20, 376, 'how far it is', 'l') + C(20, 390, 46, [['storage', 150, 'disk', 'tested'], ['elections', 150, 'disk', 'tested'], ['copying the log', 190, 'disk', 'tested'], ['commit', 140, 'plan', 'next'], ['snapshots', 150, 'plan', 'later'], ['network', 140, 'plan', 'later']]); },
  steps: ['A follower that hears nothing for 150 to 300 ms asks for votes. A majority makes it the leader.',
    'Votes and entries are fsynced before anyone is told about them.',
    'The leader finds where a follower’s log parts from its own, one term at a time, and repairs it from there.'],
  why: 'It isn’t connected to the engine yet, so today your data lives on one machine. It’s tested on simulated clusters with lost messages, cut links and power loss in the middle of a write.',
  nums: [['Status', 'being built'], ['Heartbeat', 'every 50 ms'], ['Election', 'after 150 to 300 ms of silence']], links: [doc('raft.md'), src('raft/node.rs'), src('raft/storage.rs'), issue(54)] };

/* ───────────────────────── tours ───────────────────────── */
const tours = [
  { id: 'start', name: 'Start here', steps: [
    ['', 'This is youdaheDB: one program that keeps your data. Press Next to take it apart.'],
    ['env', 'At the bottom is your computer. The database reaches its files and clock through one small door, so tests can fake a power cut.'],
    ['wal', 'Every write lands here first. It’s on the disk before you hear OK.'],
    ['memtable', 'Then it goes into memory, sorted, where the next read finds it.'],
    ['levels', 'When memory fills, it becomes a file. Files are merged in the background, so reads stay short.'],
    ['commit', 'The engine lets writers who arrive together share one trip to the disk.'],
    ['docs', 'On top of that, plain keys become things you’d want to use: JSON documents, with indexes and SQL.'],
    ['graph', 'And connections between them, which you can follow from either end.'],
    ['server', 'A server lets many programs use it at once, each with its own login.'],
    ['clients', 'Your code talks to it from Rust, Python or TypeScript.'],
    ['backend', 'Which gets you here: an app that saves people and asks for them back.'],
    ['mcp', 'Agents come in through a door of their own, with fewer rights.'],
    ['agent', 'So Claude can remember things in the same database your app uses.'],
    ['crash', 'And this one tries to break it on every change, by killing it halfway through a write.']] },
  { id: 'write', name: 'Follow a write', steps: [
    ['clients', 'Your code saves a document. The SDK turns it into one message.'],
    ['wire', 'The message crosses as a small binary frame, with an id so its answer can find it.'],
    ['server', 'The thread for your connection reads it and reserves memory for it.'],
    ['docs', 'The JSON is checked. The document and its index entries become one batch.'],
    ['commit', 'The batch joins whatever else is waiting. One writer takes the whole group.'],
    ['wal', 'The group is added to the log and forced onto the disk. This is the slow step, and the one that counts.'],
    ['memtable', 'Now it goes into memory, where readers can see it.'],
    ['clients', 'You hear OK. From here on, pulling the plug can’t lose it.']] },
  { id: 'read', name: 'Follow a read', steps: [
    ['clients', 'Your code asks for a document by id.'],
    ['docs', 'Collection and id become one key.'],
    ['memtable', 'Look in memory first: newest data wins. Found or deleted, the search ends here.'],
    ['bloom', 'Not there? Each file’s filter says “definitely not” or “maybe”. Most files are skipped.'],
    ['sstable', 'For a “maybe”, the index points to one 4 KiB block. Read it.'],
    ['levels', 'Files are checked from newest to oldest, at most one per level below L0.'],
    ['clients', 'The document comes back.']] },
  { id: 'flush', name: 'Memory to disk', steps: [
    ['memtable', 'Memory reaches 4 MiB. It’s frozen, and a new one takes over.'],
    ['threads', 'The flush thread writes the frozen one out. Reads and writes carry on.'],
    ['sstable', 'It becomes one sorted file, fsynced and renamed into place.'],
    ['manifest', 'One line in the MANIFEST makes the file official.'],
    ['wal', 'The log files it came from aren’t needed now, and are deleted.'],
    ['levels', 'Once four of these files pile up, they’re merged down a level.']] },
  { id: 'crash', name: 'Pull the plug', steps: [
    ['wal', 'The power goes in the middle of a write. The last frame in the log is only half there.'],
    ['recovery', 'You start it again. It locks the folder and begins.'],
    ['manifest', 'The MANIFEST says which files are real. Anything else is thrown away.'],
    ['wal', 'The log is replayed. The half frame fails its checksum and is dropped: nobody was told it was saved.'],
    ['memtable', 'Memory is back as it was. Every write that got an OK is there.']] },
  { id: 'graph', name: 'Walk a graph', steps: [
    ['mcp', 'An agent asks: who do the people Ada follows, follow?'],
    ['server', 'The server checks that this user may ask, and passes it on.'],
    ['traverse', 'The walk starts at Ada with a budget for edges, results and time.'],
    ['graph', 'Ada’s edges sit side by side, so her neighbours are one short read.'],
    ['levels', 'Each page of edges comes from memory and the files, merged in order.'],
    ['mcp', 'The agent gets each person found, with the path that led there.']] }
];
window.YdbParts = { P, jobs, tours, T, B, A, C, F, dot, esc };
})();
