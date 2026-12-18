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

By default the client connects to 127.0.0.1:7878. For a desktop project,
use `Client.desktop(12345)` with the local port shown in Status. This uses
the current user's private desktop login on loopback only. Reconnect after
switching projects or restarting the desktop app.

Reuse one client. Constructor options include host, port, user, password,
poolSize (4), timeoutMs (10000), attempts (3) and tls. Credentials enable SCRAM.
Use `tls: true` or `tls: { ca, servername }` for a TLS endpoint. The standalone
server currently speaks plaintext TCP.

`docs(collection, { after, limit })` returns a page with `rows` as key/value
pairs and `next` as a cursor or null. Document operations include insert,
replace, patch, upsert, getDoc and deleteDoc. Use createIndex, indexes, find,
findRange and dropIndex for indexes. For graphs use addNode, addEdge, node,
edge, neighbours, nodes, graphs, traverse, removeEdge and removeNode. KV
operations are put, get, delete and scan. Server errors throw DatabaseError
with a numeric code. SQL statements are never replayed after an ambiguous
disconnect. Node uses JSON.parse, so use strings for integers outside the
JavaScript safe range.
