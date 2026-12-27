# youdaheDB for Python

Python 3.9 or newer. No runtime dependencies. Install the local wheel with
`python -m pip install youdahedb-0.1.0-py3-none-any.whl`.

Start the standalone server on loopback port 7878, or replace `Client()`
with `Client.desktop()` to use the desktop app's local server. It reads your
private desktop login (mode 0600) and the port the app's server is on, and
only uses loopback. `Client.desktop(12345)` still works and overrides the
saved port. If the app isn't open, calls raise `ConnectionRefusedError`
("youdaheDB isn't running — open the app"); an app older than 0.1.5 doesn't
save its port, so update it or pass the port from Status. When the app
restarts on a new port, a refused connection re-reads the file once and
follows it. No file raises `FileNotFoundError` ("Install or open the youdaheDB
app"); a malformed or oversized (over 64 KiB) one raises `ValueError`. On
Windows the file is in `%APPDATA%\dev.youdahedb.desktop`.

```python
from youdahedb import Client

with Client() as db:
    db.sql("CREATE TABLE IF NOT EXISTS people (id TEXT PRIMARY KEY, age INTEGER)")
    db.upsert("people", "ada", {"age": 32})
    print(db.sql("SELECT id FROM people WHERE age >= ?", [18])["rows"])
```

```python
import asyncio
from youdahedb import AsyncClient

async def main():
    async with AsyncClient() as db:
        print(await db.get_doc("people", "ada"))

asyncio.run(main())
```

The async API uses worker threads for blocking operations. Cancelling an
await does not roll back a write. Reuse one client per application.
`Client(host, port, user=..., password=..., pool_size=4, timeout=10, attempts=3)`
uses SCRAM when credentials are supplied. Timeout is in seconds. Pass
`tls=True` or a verifying SSL context when connecting through a TLS endpoint.
The standalone server currently speaks plaintext TCP.

To write a lot at once, use `batch`. It's all or nothing, with one disk sync for
the whole batch, so it's much faster than one call each:

```python
db.batch([
    ("upsert", "people", "ada", {"age": 36}),
    ("delete_doc", "people", "bob"),
    ("put", "greeting", "hi"),
    ("delete", "old-key"),
])
```

A batch takes at most 10,000 operations and about 4 MiB, so split bigger loads.
It needs a youdaheDB server newer than 0.1.9.

Use `docs(collection, after=cursor, limit=100)` to page. Each page contains
`rows` as key/value pairs and `next` as a cursor or None. Document operations
include insert, replace, patch, upsert, get_doc and delete_doc. Use create_index,
indexes, find, find_range and drop_index for indexes. For graphs use add_node,
add_edge, node, edge, neighbours, nodes, graphs, traverse, remove_edge and
remove_node. KV operations are put, get, delete and scan. Server errors raise
`DatabaseError` with a numeric `code`. SQL statements are never replayed after
an ambiguous disconnect.

The first time you use the SDK in a terminal it prints a one-line welcome to stderr, once per computer. It never shows in CI or piped output; set `YOUDAHEDB_NO_WELCOME=1` to hide it.
