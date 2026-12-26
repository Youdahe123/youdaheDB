# youdaheDB for Node.js and TypeScript

Node 18 or newer. Includes TypeScript declarations and has no runtime dependencies.
Install with `npm install ./youdahedb-0.1.0.tgz`. The SDK uses TCP and runs on Node.

```ts
import { Client } from "youdahedb";

async function main() {
  const db = new Client();
  try {
    await db.sql("CREATE TABLE IF NOT EXISTS people (id TEXT PRIMARY KEY, age INTEGER)");
    await db.upsert("people", "ada", { age: 32 });
    const result = await db.sql<{ id: string }>("SELECT id FROM people WHERE age >= ?", [18]);
    console.log(result.rows);
  } finally {
    db.close();
  }
}
main().catch(console.error);
```

By default the client connects to 127.0.0.1:7878. For the desktop app's
local server, use `Client.desktop()`. It reads the current user's private
desktop login (mode 0600) and the port the app's server is on, and only uses
loopback. `Client.desktop(12345)` still works and overrides the saved port.
If the app isn't open, calls reject with "youdaheDB isn't running — open the
app" (`code: "ECONNREFUSED"`); an app older than 0.1.5 doesn't save its port,
so update it or pass the port from Status. When the app restarts on a new
port, a refused connection re-reads the file once and follows it. No file
throws "Install or open the youdaheDB app" (`code: "ENOENT"`); a malformed or
oversized (over 64 KiB) one throws "the desktop login file is damaged". On
Windows the file is in `%APPDATA%\dev.youdahedb.desktop`.

Reuse one client. Constructor options include host, port, user, password,
poolSize (4), timeoutMs (10000), attempts (3) and tls. Credentials enable SCRAM.
Use `tls: true` or `tls: { ca, servername }` for a TLS endpoint. The standalone
server currently speaks plaintext TCP.

To write a lot at once, use `batch`. It's all or nothing, with one disk sync for
the whole batch, so it's much faster than one call each:

```ts
await db.batch([
  ["upsert", "people", "ada", { age: 36 }],
  ["delete_doc", "people", "bob"],
  ["put", "greeting", "hi"],
  ["delete", "old-key"],
]);
```

A batch takes at most 10,000 operations and about 4 MiB, so split bigger loads.
It needs a youdaheDB server newer than 0.1.9.

`docs(collection, { after, limit })` returns a page with `rows` as key/value
pairs and `next` as a cursor or null. Document operations include insert,
replace, patch, upsert, getDoc and deleteDoc. Use createIndex, indexes, find,
findRange and dropIndex for indexes. For graphs use addNode, addEdge, node,
edge, neighbours, nodes, graphs, traverse, removeEdge and removeNode. KV
operations are put, get, delete and scan. Server errors throw DatabaseError
with a numeric code. SQL statements are never replayed after an ambiguous
disconnect. Node uses JSON.parse, so use strings for integers outside the
JavaScript safe range.

The first time you use the SDK in a terminal it prints a one-line welcome to stderr, once per computer. It never shows in CI or piped output; set `YOUDAHEDB_NO_WELCOME=1` to hide it.
