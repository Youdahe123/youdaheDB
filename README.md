<div align="center">

<a href="https://youdahedb.dev/home.html"><img src="docs/img/hero.png" alt="youdaheDB: distributed SQL that shows its work" width="100%"></a>

# youdaheDB

[![Write-up](https://img.shields.io/badge/Read-Algorythm_Article-FF6719?style=flat-square)](https://news.algorythm.org/p/building-a-distributed-database-from)
[![Report](https://img.shields.io/badge/Read-Engineering_Report-1f6feb?style=flat-square)](https://youdahe123.github.io/pdf/project1_distributed_database.pdf)
[![Rust](https://img.shields.io/badge/Rust-std_only-000000?style=flat-square&logo=rust)](https://www.rust-lang.org/)

**[Website](https://youdahedb.dev/home.html)** · **[Docs](https://youdahedb.dev/docs.html)** · **[Console](https://youdahedb.dev/console.html)** · **[Get started](https://youdahedb.dev/start.html)** · **[Media](https://youdahedb.dev/media.html)**

</div>

**[Download the desktop app](https://youdahedb.dev/download.html)** · [Desktop guide](app/README.md) · [Wire protocol](docs/protocol.md) · [Graph traversals](docs/graph.md)

youdaheDB v0.1 is a local database for JSON documents, secondary indexes, key-value data and graphs. The desktop app starts a private server on your computer. You can create a project, edit documents and explore connections without an account.

The Rust engine uses only the standard library. The desktop app uses Tauri. Distributed SQL, replicated ranges, PostgreSQL compatibility and hosted Cloud are roadmap goals. The cluster illustrations below show that design.

<img src="docs/img/stats.png" alt="Target distributed architecture" width="100%">

> *Many engineers use databases every day. Few ever look inside one.*

<br>

<img src="docs/img/trace.png" alt="Every query, traced across the cluster: plan, route to leaseholders, parallel scan, gather" width="100%">

<img src="docs/img/terminal.png" alt="Speaks Postgres. Bring your driver: a psql session running a cross-region transaction" width="100%">

<img src="docs/img/crash.png" alt="Lose a leader. Keep writing: Raft leader failover timeline" width="100%">

<img src="docs/img/bento.png" alt="One console for the whole cluster: topology, two-phase commit, hash ring, failover, health" width="100%">

<img src="docs/img/stack.png" alt="Five layers, one database: storage, sharding, consensus, transactions, SQL" width="100%">

<sub>Cluster screens illustrate the longer-term design. See <a href="#status">Status</a>.</sub>

---

## Media

| | |
|---|---|
| 📰 **[Building a Distributed Database From Scratch](https://news.algorythm.org/p/building-a-distributed-database-from)** | Part I of a series in *Algorythm*, a community of 20k+ Black software engineers |
| 📄 **[Distributed Database Engine — Engineering Report](https://youdahe123.github.io/pdf/project1_distributed_database.pdf)** | The full 7-page system design: architecture, consensus, transactions, sharding, testing |
| 🔗 **[More projects →](https://youdahe123.github.io/index.html)** | Other infrastructure work — from-scratch replicas of Docker, Kubernetes, and more |

---

## System architecture

One server on one machine runs today: a storage engine, documents, indexes, SQL and graphs on top of it, and a server that the desktop app, the SDKs, the CLI and AI agents connect to. Spreading data over several machines is being built and isn't connected yet.

```
  Desktop app  ·  SDKs and CLI  ·  AI agents (MCP)
                        │  binary protocol over TCP
  Server: one thread per connection, SCRAM login, limits
                        │
  Documents  ·  Indexes  ·  SQL  ·  Graph and traversals
                        │  all-or-nothing batches
  Engine: group commit, many readers or one writer
        │ 1. log, fsync           │ 2. memory, then OK
  Write-ahead log             Memtable ── flush ──▶ Levels L0 to L3
                                                    listed in MANIFEST

  Not connected yet:  Raft (being built)  ·  hash ring (built)
  Planned:            transactions  ·  Postgres protocol
```

- **[The map](https://youdahedb.dev/docs.html):** click any part to see how it works, or follow a write from your code to the disk.
- **[docs/architecture.md](docs/architecture.md):** the same design in writing, with diagrams and file formats.
- **[Engineering report](https://youdahe123.github.io/pdf/project1_distributed_database.pdf):** the target for many machines, tracked as [open issues](https://github.com/Youdahe123/youdaheDB/issues).

---

## Install

Use the [Python SDK](sdk/python/README.md), [Node.js and TypeScript SDK](sdk/node/README.md) or [SQL queries](docs/sql.md) with your desktop project or a standalone local server. See [building the SDKs](sdk/README.md).

For the desktop app, use the [downloads page](https://youdahedb.dev/download.html) to sign in for the private Apple silicon Mac beta. Open **Projects**, enter a name and choose **Create local project**. In **Data**, choose **New document** to create your first collection. The [desktop guide](app/README.md) includes a two-node traversal example and instructions for building from source.

### Standalone server and CLI

No Rust needed: every [release](https://github.com/Youdahe123/youdaheDB/releases) has the server and the CLI for macOS (Apple Silicon and Intel), Linux (x86_64 and arm64, fully static) and Windows.

```
# pick your platform from the release page, e.g. Apple Silicon:
curl -LO https://github.com/Youdahe123/youdaheDB/releases/download/v0.1.2/youdahedb-0.1.2-aarch64-apple-darwin.tar.gz
curl -LO https://github.com/Youdahe123/youdaheDB/releases/download/v0.1.2/SHA256SUMS
shasum -a 256 --ignore-missing -c SHA256SUMS     # Linux: sha256sum --ignore-missing -c SHA256SUMS
tar xzf youdahedb-0.1.2-aarch64-apple-darwin.tar.gz
cd youdahedb-0.1.2-aarch64-apple-darwin

./youdahedb-server &
./youdahedb-cli put greeting "hello world"
./youdahedb-cli get greeting
```

The binaries aren't signed. On macOS, a downloaded binary is quarantined: clear it with `xattr -d com.apple.quarantine youdahedb-server youdahedb-cli`, or allow it in System Settings → Privacy & Security. On Windows, unzip and choose More info → Run anyway if SmartScreen asks.

Building from source works too: `cargo build --release` (no dependencies to download).

## Try it

```
$ cargo run

youdaheDB v0.1
commands: put <key> <value> | get <key> | delete <key> | scan | flush | compact | quit

db> put user:1 youdahe
OK
db> put user:2 alice
OK
db> get user:1
youdahe
db> scan
  user:1 = youdahe
  user:2 = alice
```

Now kill the process mid-session and start it again:

```
$ cargo run

youdaheDB v0.1
commands: put <key> <value> | get <key> | delete <key> | scan | flush | compact | quit

db> get user:1
youdahe
```

Recovery is silent: startup replays the log segments in `data/` before the first prompt. Nothing was flushed to a data file. Nothing was gracefully shut down. The data came back because every write reached disk *before* it was ever acknowledged.

That single guarantee is what the rest of the engine is built around.

### Over the network

`youdahedb-server` serves a data directory over TCP ([#19](https://github.com/Youdahe123/youdaheDB/issues/19)):

```
$ cargo run --release --bin youdahedb-server -- --dir ./data
youdahedb-server: serving ./data on 127.0.0.1:7878
```

It speaks a small binary protocol, documented in [docs/protocol.md](docs/protocol.md) and implemented for clients in `youdaheDB::wire`:
- **Framing:** every frame is a length, a kind, reserved flags and a request id. The first frame is a versioned Hello.
- **Requests:** GET, PUT, DELETE, PING and a paged SCAN; JSON documents, indexes and find (version 2); graph nodes, edges, paged neighbours and multi-hop traversals (version 3).
- **SCAN:** it collects each page under the engine's read lock and releases the lock before writing to the socket, so a slow client never holds up writers.
- **Limits and isolation:** every read and write has an absolute deadline, and connections and buffered bytes have caps. A malformed request gets an error frame instead of crashing the server.

With a users file, every connection logs in with SCRAM-SHA-256 ([#117](https://github.com/Youdahe123/youdaheDB/issues/117)), the mechanism Postgres uses. The crypto (SHA-256, HMAC, PBKDF2) is hand-written in std and checked against the RFC test vectors. The file stores verifiers only, never passwords:

```
$ printf '%s\n' "$PASSWORD" | youdahedb-server --users-file users --add-user alice
$ youdahedb-server --users-file users --dir ./data
```

There is no encryption, so the server only listens on loopback unless started with `--allow-plaintext-remote`. To reach it from another machine, use a tunnel (stunnel, spiped, WireGuard).

### From the command line

`youdahedb-cli` ([#21](https://github.com/Youdahe123/youdaheDB/issues/21)) talks to a running server:

```
$ youdahedb-cli put greeting "hello world"
OK
$ youdahedb-cli get greeting
hello world
$ youdahedb-cli --json scan --limit 2
{"key":"greeting","value":"hello world"}
$ youdahedb-cli get nope; echo $?
1
$ youdahedb-cli --user alice --password-file ~/.ydb-pass      # interactive
ydb> put "two words" 'kept as is'
OK
```

- **Exit codes, for scripts:**
  - 0 success; 1 `get` found nothing; 2 usage.
  - 3 retry later: the network, or the server busy or stopping.
  - 4 login; 5 the server refused; 6 protocol.
- **A script on stdin** stops at its first error, like `set -e`.
- **Output:** values print with control characters escaped, so a stored value can't take over your terminal. Use `get --raw` or `--json` for exact values.
- **Passwords** come from a `chmod 600` file or `$YOUDAHEDB_PASSWORD`. Never a flag, since anyone on the machine can see a command line in `ps`.
- **`--help`** has the details.

### Use youdaheDB from Claude

`youdahedb-mcp` ([#129](https://github.com/Youdahe123/youdaheDB/issues/129)) serves youdaheDB to Claude as [Model Context Protocol](https://modelcontextprotocol.io) tools over stdio: list collections, get and find documents, scan keys, walk graphs. It ships in the release archive next to `youdahedb-server`. It logs in as an existing user, so give it a read-only one and put that password alone in a `chmod 600` file. Writes stay off unless you add `--allow-writes`, and every answer is capped at 64 KiB.

```
$ printf '%s\n' "$PASSWORD" | youdahedb-server --users-file users --add-user agent --read-only
$ claude mcp add youdahedb -- /usr/local/bin/youdahedb-mcp --addr 127.0.0.1:7878 --user agent --password-file ~/.youdahedb/agent.pw
```

For Claude Desktop, put `{"mcpServers":{"youdahedb":{"command":"/usr/local/bin/youdahedb-mcp","args":["--addr","127.0.0.1:7878","--user","agent","--password-file","/Users/you/.youdahedb/agent.pw"]}}}` in `claude_desktop_config.json` (Settings, Developer, Edit Config) and restart it. Use absolute paths, since Desktop doesn't expand `~`.

The desktop app bundles only `youdahedb-server`, not the MCP server, so install `youdahedb-mcp` from the release archive. The app's server picks a new port on every launch, and the status bar shows it; use that for `--addr`. The app's own login (`credential.json` in the app-data folder) is the read-write `admin`, so don't hand it to an agent. Add a read-only user to the app's `users` file with the bundled server instead (`printf '%s\n' "$PASSWORD" | "/Applications/youdaheDB.app/Contents/MacOS/youdahedb-server" --users-file ~/Library/Application\ Support/dev.youdahedb.desktop/users --add-user agent --read-only`), then relaunch the app. [docs/mcp.md](docs/mcp.md) covers every flag and tool.

### From Rust

`youdaheDB::client` ([#20](https://github.com/Youdahe123/youdaheDB/issues/20)) is the client: one connection, or a pool shared between threads. Like the rest of the project, it uses no dependencies.

```rust
use youdaheDB::client::{Client, Options, Pool};

let mut db = Client::connect_with("127.0.0.1:7878", Options::new().login("alice", &password))?;
db.put("user:1", "ada")?;
for row in db.scan("user:".."user;") {
    let (key, value) = row?;
}

let pool = Pool::new("127.0.0.1:7878", Options::new().login("alice", &password), 8)?;
pool.put("k", "v")?;          // any thread; at most 8 connections
```

- **Errors** are typed: `Network`, `Protocol`, `Server { code, .. }`, `InvalidInput` and `PoolExhausted`.
- **Retries:** network failures, `BUSY` and `SHUTTING_DOWN` are retried on a fresh connection, after a random wait that doubles each time. Every operation is idempotent. Still, a PUT whose answer was lost may be written twice, and the second write can overwrite a newer value.
- **Logins:** the client checks the server's signature before it trusts the login, and refuses more than 1,000,000 PBKDF2 iterations. With no TLS, an impersonating server can test password guesses against the client's proof; `Options::min_iterations` stops it from asking for a cheap count. A pool runs PBKDF2 once and caches the result.

### Configuration

Every setting has a default, so no config file is needed ([#22](https://github.com/Youdahe123/youdaheDB/issues/22)). To change one, put it in a file or pass a flag; a flag beats the file:

```
$ youdahedb-server --config db.toml --memtable-size 16MiB
$ youdahedb-server --config db.toml --print-config   # the effective settings, as a config file
```

A bad setting stops startup with the line it came from, before the data directory is opened:

```
youdahedb-server: db.toml:5: compaction.l0_stop = 4: must be greater than compaction.l0_trigger (8)
```

Exit status 2 means a configuration or usage error; 1 means the data directory couldn't be opened or the port bound. `--listen` takes an IP address or `localhost:PORT` and no longer looks up other host names. Every key, its default and its range are in [docs/config.md](docs/config.md).

### Backups

After 0.1.9; until then, build the server from source.

```sh
youdahedb-server --dir ./data --backup /backups/monday     # with the server stopped
youdahedb-server --dir ./restored --restore /backups/monday
```

A backup is checked record by record as it is made, and checked again before a restore writes anything. From Rust, `db.backup(path)` works while the database is in use. Logins live in the users file, not in the backup. See [docs/backup.md](docs/backup.md).

---

## Sharing the engine between threads

The Rust executable and library use `Engine`, a clonable handle sharing one
`Arc<RwLock<LsmTree>>`. Requires Rust 1.89 or newer, with zero external crates.
Open a data directory once, then clone the handle:

```rust
use youdaheDB::Engine;

fn main() -> std::io::Result<()> {
    let db = Engine::open("data")?;
    let writer = db.clone();
    std::thread::spawn(move || writer.put("user:1", "alice"))
        .join().expect("writer panicked")?;
    assert_eq!(db.get("user:1")?, Some("alice".to_string()));
    Ok(())
}
```

`get`, `scan`, and `sstable_count` share a read lock. `put`, `delete`, and
`flush` take the exclusive write lock, including WAL synchronization. Automatic
flushes run on a background thread (#16) and take it only to freeze the
memtable and to commit the new table. Multiple readers can run together; a writer excludes all
other operations. Scheduling fairness is determined by the platform's
`RwLock`; no bounded writer-wait guarantee is made.

`scan()` returns a `Scan` guard. Its `iter()` method streams the existing merge
iterator, so the engine does not allocate a second copy of the entire dataset.
The guard retains a consistent view by holding the read lock. Writers wait
until the **guard is dropped**, even if its iterator is exhausted or dropped:

```rust
fn example(db: &youdaheDB::Engine) -> std::io::Result<()> {
    {
        let scan = db.scan()?;
        for entry in scan.iter()? {
            let (key, value) = entry?;
            println!("{key} = {value}");
        }
    } // read lock released here; an early return also releases it
    db.put("key", "value")?;
    Ok(())
}
```

`scan_range(start, end)` returns keys in `[start, end)`: the start is included,
the end is excluded, and `None` leaves either endpoint unbounded. Equal or
reversed endpoints yield no rows. `scan_prefix(prefix)` returns keys starting
with the prefix; an empty prefix matches every key. Both methods copy their
bounds and return the same `Scan` guard as `scan()`. Keys use Rust string
ordering and prefix matching without Unicode normalization.

```rust
use youdaheDB::Engine;

fn main() -> std::io::Result<()> {
    let db = Engine::open("./data")?;
    db.put("user:1", "youdahe")?;
    {
        let scan = db.scan_range(Some("user:"), Some("user;"))?;
        for entry in scan.iter()? {
            let (key, value) = entry?;
            println!("{key} = {value}");
        }
    } // releases the read lock before the next write
    db.delete("user:1")?;
    Ok(())
}
```

For a prefix view, replace the scan line with
`let scan = db.scan_prefix("user:")?;`. Both forms preserve newest-value and
tombstone semantics. They stream through existing sources; they do not yet
seek to the lower bound, and may surface I/O errors while reading earlier keys.
Even an empty scan holds its read lock until its guard is dropped.

Keep scan scopes short. Do not call other `Engine` methods while holding a
scan guard: writes would deadlock, and even recursive reads can deadlock if
a writer is queued. Slow output from the REPL can hold a scan open longer.
I/O failures are returned from `iter()` or from individual iterator entries.
Callers that need owned results may explicitly collect the iterator.

The storage layer acquires an exclusive OS lock on `data/LOCK` **before**
loading tables or replaying the WAL. A second open, in the same process or
another process, returns `io::ErrorKind::WouldBlock`. Ownership lasts until
the last shared handle is dropped; process termination also releases it.
The empty `LOCK` file deliberately remains on disk. Do not delete it while
the database is open: recreating it would bypass ownership of the original
file. This uses [standard-library file locking](https://doc.rust-lang.org/std/fs/struct.File.html#method.try_lock);
it coordinates cooperating engines on filesystems supporting that facility,
and cannot prevent older binaries or other programs from modifying the files.

If a writer panics while holding the thread lock, subsequent operations return
an error identifying the poisoned lock. Ordinary I/O errors do not poison it
and do not promise rollback: a failed write may already have reached the WAL
or memory. Individual operations are synchronized; multiple calls are not a
transaction. Flushes and compaction run on background threads (#16, #17).

### Contention measurement

Run the opt-in benchmark (excluded from normal tests):

```bash
cargo test --release contention_benchmark -- --ignored --nocapture
# Optional: configure dataset and repetitions
YOUDAHEDB_BENCH_OPS=10000 YOUDAHEDB_BENCH_KEYS=65536 YOUDAHEDB_BENCH_VALUE_BYTES=512 YOUDAHEDB_BENCH_REPEATS=5 cargo test --release contention_benchmark -- --ignored --nocapture
```

Defaults are 5,000 operations per scenario, 16,384 keys, 256-byte values, and
three repetitions. Each scenario starts with a fresh copy of the same SSTable
and an empty memtable/WAL. Fixture construction, copying, and opening are
excluded from timing. Workloads use a fixed operation/key sequence, either
100% reads or 90% reads / 10% overwrites. Thread scheduling is not deterministic.

The harness calls **public `Engine::get` and `Engine::put`**, at 1, 8, and 16
threads, and compares with a direct single-threaded `LsmTree` baseline. It
reports throughput plus separate read and write p50/p95/p99 operation latency
and lock-acquisition latency for every repetition. Lock timing uses test-only
instrumentation; production builds have no timing overhead. The direct
baseline has no thread lock and reports zero lock wait.

Results and interpretation are in [the contention report](docs/contention.md).
This remains a local microbenchmark: the dataset fits in RAM, OS caching is
uncontrolled, execution order is fixed, and clock instrumentation adds overhead
to the shared API. Overwrites move some keys into memory. Default timed writes
do not fill the memtable, so these measurements do not cover flush stalls,
large streaming scans, networking, or compaction. They do not replace the
broader benchmark harness planned in issue #14. Repeat with your workload
before choosing finer locks or group commit.

## Storage engine

### The write path

```
   put("user:1", "youdahe")
             │
             ▼
   ┌───────────────────┐
   │  Write-Ahead Log  │   append + fsync — durable before anything else
   └─────────┬─────────┘
             │
             ▼
   ┌───────────────────┐
   │     MemTable      │   sorted, in RAM — instant
   └─────────┬─────────┘
             │
             ▼
        ack the client
```

Every write is serialized and appended to the WAL, a sequential append-only file. Only once that write is confirmed durable is it applied to the in-memory MemTable. When the MemTable crosses its size threshold it is frozen, a fresh one takes over incoming writes, and the frozen one is flushed to disk as an immutable SSTable. The file is written without the engine's lock, so other threads keep reading and writing during a flush; only the short manifest commit at the end excludes them. With one writer driving four 4 MiB flushes, a concurrent reader's median `get` went from 18 ms to 24 µs and p99 from 1.06 s to 184 ms. Most of the remaining worst case was leveled compaction running under the lock; it now merges on its own thread ([#17](https://github.com/Youdahe123/youdaheDB/issues/17)). If a flush fails, the frozen memtable is kept (its data is still in the WAL) and writes are refused once the next memtable fills, until a flush succeeds.

**Background flush** ([#16](https://github.com/Youdahe123/youdaheDB/issues/16)). No write does flush I/O anymore. The write that fills the memtable hands it to the engine's flush thread and returns; writes carry on into a fresh memtable. They wait only if that one fills too before the flush is done, so memory stays bounded at two memtables (plus one group or batch of overshoot). A failed or panicked flush turns into a write error once both are full, never a hang, and `flush()` or a reopen retries it. Dropping the last `Engine` clone makes one attempt at a frozen memtable and joins the thread; a full active memtable is simply replayed from the WAL on the next open. With 8 writers (40,000 × 1 KiB puts, 3 runs each, release build), throughput and p50 are unchanged at about 950 writes/s and 8 ms, while p99.9 put latency fell from 163–353 ms to 33–90 ms and the worst put from about 1.3 s to 0.55–0.83 s. With a single writer the fsync dominates and nothing moves beyond noise (p50 4 ms both ways). The worst puts that remained were the manifest commit and leveled compaction under the write lock; [#17](https://github.com/Youdahe123/youdaheDB/issues/17) moved the compaction off it.

### The read path

```
   get("user:1")
             │
             ▼
       MemTable ──── Found ────► return value
             │
        NotFound          Deleted ──► return "not found", STOP
             │
             ▼
    SSTables, newest → oldest
        └─ bloom filter first (#5): "definitely not here" skips the table
```

Reads traverse the hierarchy newest to oldest and stop at the first answer. Each SSTable carries a Bloom filter ([#5](https://github.com/Youdahe123/youdaheDB/issues/5)), 10 bits per key and about a 1% false-positive rate, checked before anything else; a key it rules out costs no index search and no I/O. Otherwise the lookup binary-searches the table's sparse index ([#6](https://github.com/Youdahe123/youdaheDB/issues/6)): records are grouped into ~4 KiB blocks and only each block's first key is kept in memory, so the search finds the one block that could hold the key, reads it in a single I/O and scans it. For 10,000 keys that index is 7.6 KB across 185 blocks, against 410 KB for one entry per key. Because the sparse index can't say a key is absent, the filter is what keeps a miss off disk. Range scans use a merge iterator over a priority queue across all levels, yielding keys in sorted order.

### Write-Ahead Log

An append-only file where every operation is recorded before it is applied anywhere else. Think of a receipt printer: the kitchen gets the ticket before the order is prepared. If the process dies, you replay the tickets and reconstruct exactly where you left off.

Appending is `O(1)` and needs no seek, which is why a WAL is fast despite touching disk on every write — sequential disk writes are cheap, random ones are not.

**On-disk format** — little-endian. The file starts with a 16-byte header, then one batch frame per fsync:

```
header: [ magic "YDBWAL02" ][ salt: u32 ][ header_crc: u32 ]
frame:  [ head_crc: u32 ][ count: u32 ][ body_len: u32 ][ body_crc: u32 ][ body ]
body:   count × [ key_len: u32 ][ val_len: u32 ][ key ][ value ]
record: [ head_crc: u32 ][ key_len: u32 ][ val_len: u32 ][ body_crc: u32 ][ key ][ value ]   (SSTables, manifest, v1 logs)
```

`head_crc` covers the lengths and `body_crc`, and is checked before any length is trusted. `body_crc` covers the key and value (in a frame, the whole body). Both are CRC-32 seeded with the file's random salt, so a record copied into a value, or left over from an older file, can't pass the check. Keys are capped at 64 KiB and values at 4 MiB. SSTables use the same records behind a `YDBSST02` header, followed by the index, the Bloom filter and a footer whose CRC covers both. Tables written before filters (`YDBSST01`) are still read, with every key treated as a maybe.

**Group commit** ([#18](https://github.com/Youdahe123/youdaheDB/issues/18)). Writers queue up, and whichever finds no commit running becomes the leader: it takes everything queued (up to 1 MiB or 512 writes), writes it as one frame, fsyncs once, and wakes the rest. There is no wait window, so a lone writer pays exactly one fsync per write, as before; a group is whatever piled up while the previous fsync ran. Each writer still returns only after its own frame is on disk. A group is one frame under one checksum on purpose: power loss mid-fsync can keep some of a write's pages and drop others, and with one record per write that would leave intact records behind a hole, which replay refuses as corruption. With frames, the torn group is the last frame and is dropped whole; none of it was acknowledged. If the write or fsync fails, every writer in the group gets the error and none of the group reaches the memtable. Segments written before #18 (`YDBWAL01`) are still replayed, and never appended to: the first write after open starts a new segment. Older builds refuse to open a `YDBWAL02` log, so a downgrade works only until the first write after upgrading; keep a backup if you might roll back. An older build reports this as `UnknownFormat` on a `wal-*.log`: the directory was written by a newer build, and the data is intact.

Measured with `cargo test --release --test group_commit -- --ignored --nocapture` (100-byte values, real fsync, Apple M5 MacBook Air, median of 3 interleaved runs). "Before" is the same test file run on the commit before #18 (e87ae18), which has the same public API:

| Writers | Before | After | fsyncs per write | p50 write, before → after | p99 write, before → after |
|---|---|---|---|---|---|
| 1 | 323 writes/s | 317 writes/s | 1.00 | 3.0 → 3.0 ms | 4.1 → 4.3 ms |
| 8 | 303 writes/s | 1,362 writes/s | 0.24 | 3.0 → 6.0 ms | 8.8 → 7.0 ms |
| 64 | 311 writes/s | 8,823 writes/s | 0.03 | 3.0 → 7.0 ms | 4.5 s → 8.1 ms |

The 64-writer p99 before was writers starving behind the write lock, each holding it for its own fsync. The median write gets slower with 8 or more writers, because a write that arrives mid-fsync waits for that one and then its own. The fsync still runs under the write lock, so readers wait behind it as before; taking it off the read path is a separate change.

**Batch writes** ([#70](https://github.com/Youdahe123/youdaheDB/issues/70)). `db.write(batch)` takes a `WriteBatch` of puts and deletes; `put_batch` and `delete_batch` are shorthands. A batch rides the group-commit queue as one request that is never split, so it is one frame and one fsync. Per engine it is atomic: after a crash a batch is all there or all gone, and a scan sees all of it or none of it. Separate `get` calls can straddle a batch, since there are no snapshots yet. It is not a transaction (no reads or conditions inside it). `InvalidInput` means nothing was written; any other error means the batch is entirely present or entirely absent after reopen, so retries should be idempotent. A batch's log frame is capped at 16 MiB, and the memtable takes a batch whole, so it can run past its 4 MiB limit by one batch before the flush.

One writer, 1 KiB values, real fsync, median of 3 runs (`cargo test --release --test batch_write -- --ignored --nocapture`):

| Batch size | Writes/s | fsyncs per write |
|---|---|---|
| 1 | 283 | 1.00 |
| 10 | 2,341 | 0.10 |
| 100 | 12,506 | 0.011 |
| 1000 | 24,508 | 0.0016 |

Past about 100 the fsync stops being the cost: the bitwise CRC-32 and the flushes that 20 MB of writes trigger take over. At batch 1000 each frame is about 1 MiB, the size of a log segment, so nearly every batch also starts a new segment (one more fsync, 0.0016 per write instead of 0.001).

A delete writes `u32::MAX` in the value-length slot as a tombstone sentinel, so replay can tell a deletion from a zero-length string.

On replay, a damaged record with nothing intact after it is a write torn by a crash, and gets cut off. A damaged record with intact records after it is real corruption, so the engine refuses to open and leaves the file untouched rather than drop acknowledged writes. Data directories from before this format are refused with an `UnknownFormat` error.

**Why a log can represent a map.** It doesn't, directly — it represents *history*. Replay it front to back and later records overwrite earlier ones; the final state is the map. That is also why replay is idempotent: re-running the same history twice lands on the same result, which is what makes crash recovery safe to retry.

### MemTable

The engine's live in-memory view of the newest data. Backed by a `BTreeMap`, not a `HashMap`, and the choice is deliberate: a hash map is marginally faster for the point lookups a memtable mostly serves, but it destroys key order. Sorted order buys two things — range scans by key prefix, and a flush that is a straight sequential write with no sort step.

The MemTable tracks its own size so a flush fires before RAM is exhausted. Overwriting a key *replaces* its bytes rather than adding to them, so the counter reflects current contents rather than everything ever written — otherwise a workload hammering a few hot keys would flush far too early.

*The engineering report specifies a concurrent skip list for lock-free reads under concurrency; the current single-threaded implementation uses a `BTreeMap`, which has the same ordering guarantees.*

### Tombstones

The piece that makes deletes correct, and the one that is easiest to get wrong.

Deleting a key cannot mean removing it from the MemTable. Older copies may already sit in files on disk. Remove the entry and a read falls straight through to those files, finds the old value, and returns it — **the deleted key comes back**.

So a delete is a *write*. It stores a `None` at that key: a marker that occupies a real slot and shadows everything beneath it. Which means a lookup in any single layer has three outcomes, not two:

| Result | Meaning | What the read path does |
|---|---|---|
| `Found(v)` | live value in this layer | return it |
| `Deleted` | tombstone in this layer | return "not found" and **stop searching** |
| `NotFound` | this layer has never seen the key | keep searching older layers |

Collapse the last two into a single `Option::None` — the obvious API — and the engine loses the ability to distinguish *"this key is deleted"* from *"I don't know about this key"*. One means stop; the other means keep going. That distinction is the whole reason deletes work.

In an LSM-tree, deleting data always makes the database bigger. It only gets smaller during compaction.

### Compaction

As SSTables accumulate, every read miss searches more files and superseded values are never reclaimed. Leveled compaction ([#10](https://github.com/Youdahe123/youdaheDB/issues/10)) runs after every flush. L0 holds flushed tables, which may overlap; L1 to L3 hold sorted runs whose tables never overlap, each level 10x the size target of the one above (10 MiB, 100 MiB, then the bottom). When L0 reaches 4 tables, all of it merges into the L1 tables it overlaps. When a deeper level is over target, the table that would drag the fewest bytes below with it merges into the next level, or simply moves down if nothing there overlaps it. Output is cut into ~2 MiB tables with fresh Bloom filters and indexes. A tombstone is dropped only when no deeper level could still hold the key. Each compaction reserves its output ids in the MANIFEST before writing, then commits with one edit, so a crash leaves exactly one of inputs or outputs live. A compaction that fails deletes its partial output and pauses automatic compaction until the database is reopened. `compact()` squashes everything into the bottom level on demand.

**Background compaction** ([#17](https://github.com/Youdahe123/youdaheDB/issues/17)). Compaction runs on its own thread, one job at a time. A job takes the write lock only to pick its inputs and reserve output ids, and again to commit; the merge itself (reading every input, writing and fsyncing every output) runs with no lock, so gets, puts and scans carry on. Inputs are unlinked after the lock is released. A flush whose table id fell behind a compaction's edit takes a fresh id before committing, so the two never refuse each other. `db.set_compaction_rate(bytes_per_sec)` caps the merge with a token bucket (100 ms refill; 0, the default, is unlimited); the change applies within 100 ms, even mid-job. If compaction falls behind and L0 reaches 12 tables, flushes wait for it, and writes then wait for room; if compaction has failed, L0 just grows instead. `compact()` makes a running background job stop at its next entry, and dropping the engine cancels it the same way; a cancelled job deletes what it wrote.

Measured on a laptop SSD, release build, 3 runs each. The first table has 8 writers putting 1 KiB values plus a reader doing 1,000 gets/s, for 60 s, with each compaction setting:

| compaction | writes/s | write p99.9 | write max | deepest L0 |
|---|---|---|---|---|
| off | 524–531 | 78–88 ms | 105–344 ms | 19 tables |
| unlimited | 498–510 | 84–103 ms | 126–236 ms | 4 |
| 32 MiB/s | 473–499 | 90–102 ms | 157–336 ms | 4 |
| 4 MiB/s | 471–496 | 83–87 ms | 162–331 ms | 4 |

Background compaction costs writes about 5% here, and it keeps L0 at 4 tables instead of 19. On this workload compaction averages about 1 MiB/s, so neither cap binds and the rate limit makes no measurable difference. It is there for disks where compaction bursts compete with WAL fsyncs. Gets wait about 6.5 ms (p50) with every setting: that is the engine's single lock ([#15](https://github.com/Youdahe123/youdaheDB/issues/15)), not compaction.

The bigger change shows in the #16 benchmark, 8 writers × 5,000 × 1 KiB, now that a compaction no longer holds the write lock while it merges:

| | before #16 | #16 | #17 |
|---|---|---|---|
| throughput | 875–957 w/s | 955–978 w/s | 990–998 w/s |
| p99.9 | 163–353 ms | 33–90 ms | 29–30 ms |
| max | 1.27–1.32 s | 0.55–0.83 s | 147–190 ms |

A tombstone may only be dropped once **no older run can still hold that key**. Drop it early and the delete is undone.

---

## The invariants

Ordering rules the engine is built on. Each is one line of code, and each one, reversed, produces a bug that stays invisible until the worst possible moment.

**1. WAL append and fsync completes before the MemTable is touched.**
Reverse it and a crash in the gap loses a write that was already acknowledged. The client was told "OK" for data that no longer exists.

**2. A flushed SSTable is durable before the WAL is cleared.**
Reverse it and a crash in that window destroys data that exists in neither place — not in the log, not yet in the file.

**3. A tombstone halts the read path.**
Fall through one into an older layer and deleted keys resurrect.

**4. Opening writes the newest log again before building on it.**
After a failed fsync, the lost bytes can still read back, and another fsync can succeed without storing them ([#211](https://github.com/Youdahe123/youdaheDB/issues/211)). Trust them and the next power loss takes acknowledged writes, or leaves a log that won't open. So every open copies the newest log to a new file, fsyncs it and renames it into place.

**4. The hash must be stable across restarts.**
Rust's default `HashMap` hasher is seeded per process. A Bloom filter written today would reject its own keys tomorrow — a silent read failure no single-process test can catch. The same rule governs shard routing: an unstable hash relocates every key on restart.

### How it's tested

Every pull request runs, on Linux and macOS (the test suite on Windows too):
- **The test suite** (`ci.yml`): unit and integration tests, including the model-checked crash tests on the simulated `MemEnv` and the `crash_writer` tests that kill a real process mid-write and check every acknowledged write.
- **Clippy and rustfmt** (`ci.yml`). Clippy bans direct OS calls in engine code.
- **Guards** (`qa.yml`):
  - the engine has no dependencies (`cargo tree` lists only itself);
  - it has no `unsafe` (`forbid(unsafe_code)`);
  - the docs build without warnings.
- **A one-minute fuzz smoke test** (`qa.yml`) of each [cargo-fuzz](https://rust-fuzz.github.io/book/) target in `fuzz/`:
  - `open_damaged` edits one file of a real database (WAL, MANIFEST or a table) and then opens, reads, writes, flushes, compacts and reopens it. Every outcome must be an error, never a panic, hang or memory blowup.
  - `ops_model` runs operation sequences, with crashes and reopens, against a `BTreeMap` model.

  Checksums pass when built for fuzzing (`cfg(fuzzing)`), so the fuzzer reaches the parsers behind them. A malicious file can carry valid checksums anyway.

Every night (`qa-nightly.yml`), each fuzz target runs for 10 minutes on a corpus that grows from night to night. Every Sunday, [cargo-mutants](https://mutants.rs) mutates the on-disk format code to find what the tests don't check. The fuzz crate is its own workspace, so the engine never builds against libFuzzer.

Run them locally:

```
cargo +nightly fuzz run ops_model -- -max_total_time=60     # needs: cargo install cargo-fuzz
cargo mutants --file src/record.rs -- --lib                 # needs: cargo install cargo-mutants
```

---

## Beyond the storage engine

Designed in the [engineering report](https://youdahe123.github.io/pdf/project1_distributed_database.pdf).
The consistent hash ring is implemented. Raft's storage, elections and log replication
work in tests ([design](docs/raft.md)), but nothing uses them yet. The rest is planned.

### Consensus — Raft, one group per shard

Per-shard isolation means consensus overhead scales with the number of *active* shards rather than total cluster size.

Followers hold a randomized election timeout (150–300ms). Miss a heartbeat and a follower becomes a candidate, increments the term, votes for itself, and requests votes from its peers; a majority wins. Randomization keeps split votes rare and short-lived.

The leader takes all writes, assigns each a monotonically increasing log index, and replicates via AppendEntries. An entry commits once a majority has durably stored it. **Because commit quorums and election quorums always overlap, any newly elected leader is guaranteed to have seen every previously committed entry** — that overlap is the safety proof, not a rule to memorize.

Periodic snapshots cap unbounded log growth; joint consensus makes membership changes safe against split-brain.

### Transactions — 2PC, OCC, HLC

**Two-phase commit** coordinates transactions spanning multiple Raft groups. In the prepare phase each shard takes locks, validates constraints, and writes a prepare record to its WAL. Unanimous yes and the coordinator writes a commit decision, then broadcasts. The decision record is what makes crash recovery possible — on restart, in-doubt transactions resolve by reading the coordinator's log.

**Optimistic concurrency control** suits read-heavy, low-contention workloads: transactions read freely while recording the versions they touched, and validation at commit time checks whether anything changed underneath them. Pass and the writes apply atomically; fail and the transaction retries with fresh reads.

**Hybrid Logical Clocks** give causally consistent timestamps without GPS or atomic clocks. A physical component tracks wall time with bounded drift; a logical counter breaks ties when physical stamps collide, yielding a total order that respects causality.

### Query layer & routing

SQL over a PostgreSQL-compatible wire protocol. An LALR parser builds an AST; a cost-based planner uses data distribution statistics, index availability and estimated cardinalities to choose between scan strategies, join algorithms and execution order.

The router keeps a live map of shard locations and measured round-trip times:

| Consistency | Served from | Trade |
|---|---|---|
| **Strong** | the Raft leader for that shard | always current, serialized through one node |
| **Eventual** | any replica, nearest preferred | fast and parallel, may lag |
| **Causal** | any follower caught up to the required HLC timestamp | reads reflect all causally preceding writes |

### Sharding & multi-region replication

The library now exposes `HashRing` for deterministic key-to-node ownership,
with configurable virtual positions (256 per node by default). See the
[API, placement contract, and distribution measurements](docs/hash-ring.md).
Request routing, replication, and data migration remain future work.

Consistent hashing with 256 virtual nodes per physical node, so a node joining or leaving remaps only a proportional fraction of keys rather than reshuffling the entire keyspace. Each shard replicates across a configurable number of regions (default 3) under placement constraints — for example, at least one replica each in US-East, US-West and EU-West.

Rebalancing triggers when shard sizes diverge past a threshold: oversized shards split at their midpoint key, undersized neighbours merge. Reads continue from existing replicas throughout. Eventually consistent replicas resolve conflicts with CRDTs for commutative operations and vector clocks for detecting genuinely conflicting writes.

### Observability & testing

Planned: Prometheus metrics at every layer — compaction rates and amplification factors, Raft election frequency and replication lag, query latency percentiles, transaction commit/abort ratios — with OpenTelemetry trace context propagated end to end.

Correctness will be verified by Jepsen-style chaos testing: network partitions, clock skew, process crashes and disk failures injected while concurrent clients run transactions, followed by linearizability analysis of the committed history. No committed data lost, no stale reads under strong consistency.

---

## Benchmarks

Measured with the harness in [`src/bin/bench.rs`](src/bin/bench.rs). Workloads are seeded, so every run with the same flags issues the same keys and values in the same order. Reproduce any row:

```bash
cargo run --release --bin bench -- --ops 50000 --keys 10000 --value-size 100 --read-pct 95 --dist zipfian
cargo run --release --bin bench -- --target redis --redis 127.0.0.1:6379   # same workload against Redis
```

Apple M5 MacBook Air, 16 GB, macOS 26, internal SSD, Rust 1.95, Redis 8.8. One client, one request at a time, 10,000 keys of 100 bytes loaded first.

| Workload | System | Throughput | Read p50 / p99 | Write p50 / p99 |
|---|---|---|---|---|
| 50% reads, uniform | youdaheDB (fsync every write) | 610 ops/s | 2.5 / 8.1 µs | 3.0 / 5.0 ms |
| 50% reads, uniform | Redis, AOF `appendfsync always` | 441 ops/s | 242 / 683 µs | 3.8 / 15.0 ms |
| 95% reads, zipfian | youdaheDB (fsync every write) | 6,254 ops/s | 1.5 / 3.8 µs | 3.0 / 5.0 ms |
| 95% reads, zipfian | Redis, AOF `appendfsync always` | 2,740 ops/s | 131 / 331 µs | 4.1 / 11.1 ms |
| 100% reads, uniform | Redis, AOF `appendfsync always` | 14,999 ops/s | 64 / 151 µs | — |
| 50% reads, uniform | Redis, AOF `appendfsync everysec` | 15,914 ops/s | 63 / 74 µs | 65 / 77 µs |

**What these numbers mean, and don't:**

- **One client, so no batching shows up.** Every durable write costs about 3–4 ms on this disk, which is its flush time. youdaheDB fsyncs inside its write lock on every put. Redis with `appendfsync always` fsyncs once per event-loop pass, covering every client's writes in that pass, so with many clients Redis would pull ahead on writes. Group commit (#18) now does the same across youdaheDB's concurrent writers (see the WAL section), but this benchmark has one client, so it can't show it. A single writer doing one put at a time still loads at about 270 writes/s; batch writes (#70) take a bulk load to about 24,500 writes/s.
- **The read gap has two parts.** The loopback round trip is about 63 µs: that's Redis's read latency with no writes in the mix (the 100%-reads row) or with `everysec`. The rest, up to 242 µs, shows up only when fsyncs are frequent. It grows with the write share, so it is tied to Redis waiting on its fsyncs, not to lookup speed. youdaheDB runs embedded in the benchmark process and pays neither cost. The `always` rows' throughput gap comes from that. So this compares an embedded library with a server; a like-for-like comparison waits for youdaheDB's own server (#19).
- **Everything here fits in memory.** 10,000 keys of 100 bytes never fill the 4 MiB memtable, so reads are an in-memory map lookup. With 1 KB values (10 MB, two flushes), reads that go to SSTables measured **96 µs p50 / 373 µs p99**, because each lookup opens the file. Those numbers predate the sparse index and bloom filters (#5, #6), which change how many bytes a lookup reads but not the cost of opening the file; a block cache is what fixes that.
- **Redis does things youdaheDB doesn't:** expiry, eviction, data types, replication, a network server. youdaheDB has none of those, and no compression.
- **`everysec` is not a durability match.** It acknowledges before the fsync, so up to a second of acknowledged writes can be lost. It's in the table to show what fsync costs.
- **Zipfian follows YCSB:** ranks drawn over YCSB's 10^10 item space, then hashed into the keyspace (`ScrambledZipfianGenerator`). Keys, operation choice and values come from separate seeded streams, so changing the value size or read ratio doesn't change which keys are touched.

**Traces** ([#104](https://github.com/Youdahe123/youdaheDB/issues/104)). `db.get_traced(key)` returns the value and what the read did: the lock wait, each memtable and table it checked or skipped, and the time each took ([docs/trace.md](docs/trace.md)). A plain `get` pays nothing for it. Against the commit before, p50 differed by 2% or less, which is within the noise between identical builds. The same keys read both ways, 40,000 times each, 5,000 keys, 100% reads:

| Reads from | `get` p50 / p99 | `get_traced` p50 / p99 |
|---|---|---|
| Memory (100-byte values) | 0.08 / 0.25 µs | 0.25 / 0.38 µs |
| Mostly a table file (1 KB values) | 19.7 / 45.1 µs | 19.8 / 45.1 µs |

```bash
cargo run --release --bin bench -- --ops 40000 --keys 5000 --value-size 1024 --read-pct 100 --trace on
```

Writes have `put_traced`, `delete_traced` and `write_traced`: the wait for the group commit, the lock, room in the memtable, the log write and the fsync. On a real disk the fsync takes milliseconds and hides what tracing costs. With an in-memory disk, where fsync is free, the median of 20 runs of a plain `put` was 1.43 µs against 1.42 µs for the commit before, well within the spread between runs.

**Amplification** (from `Engine::stats()`):

| Workload | Write amplification | Space amplification |
|---|---|---|
| 100-byte values, no flush | 1.14x (WAL record and header overhead) | 2.28x: the WAL holds every overwrite until the next flush |
| 1 KB values, 2 flushes | 1.73x during the run, 2.45x counting a final full compaction | 1.24x |

Compaction write amplification (flushed + compacted bytes per flushed byte; the WAL is the same for both and left out), leveled vs the old merge-everything policy (merge every 4 flushes), same workload, 100-byte values (`cargo test --release --lib measure_write_amp -- --ignored --nocapture`):

| Workload | Full merge | Leveled |
|---|---|---|
| 1M puts over 100k keys (mostly overwrites, ~12 MB live) | 2.23x | 3.15x |
| 1M new keys (~120 MB) | 7.24x | 6.26x |
| 3M new keys (~360 MB) | 19.74x | 11.76x |

The full merge rewrites the whole dataset every time, so its cost grows with the data; leveled is bounded by the level fan-out. On a small dataset that fits in a few flushes the full merge is cheaper, which is the trade leveled makes.

---

## Status

| Layer | State | Issue |
|---|---|---|
| Write-Ahead Log — fsync before ack, replay, torn-tail recovery | ✅ built | |
| MemTable — sorted store, tombstones, size tracking | ✅ built | [#1](https://github.com/Youdahe123/youdaheDB/issues/1) |
| SSTable — flush to immutable sorted files | ✅ built | [#2](https://github.com/Youdahe123/youdaheDB/issues/2) |
| Storage engine — WAL + MemTable + SSTables behind one API | ✅ built | [#3](https://github.com/Youdahe123/youdaheDB/issues/3) |
| Range and prefix scans — merge iterator across every layer | ✅ built | [#11](https://github.com/Youdahe123/youdaheDB/issues/11) [#69](https://github.com/Youdahe123/youdaheDB/issues/69) |
| Compaction — merge all runs, reclaim tombstones | ✅ built | [#4](https://github.com/Youdahe123/youdaheDB/issues/4) |
| Atomic SSTable install — temp file, rename, directory fsync | ✅ built | [#67](https://github.com/Youdahe123/youdaheDB/issues/67) |
| Checksums — salted CRC per record, corruption refused not returned | ✅ built | [#7](https://github.com/Youdahe123/youdaheDB/issues/7) |
| Crash-recovery harness — `kill -9` in a loop, in CI | ✅ built | [#13](https://github.com/Youdahe123/youdaheDB/issues/13) |
| Thread-safe `Engine` — share one instance across threads | ✅ built | [#15](https://github.com/Youdahe123/youdaheDB/issues/15) |
| REPL — put / get / delete / scan / flush / compact, graph node / edge / out / in | ✅ built | |
| Consistent hash ring — 256 virtual nodes (not yet wired in) | ✅ built | |
| Benchmark harness — seeded workloads, latency percentiles, amplification, Redis comparison | ✅ built | [#14](https://github.com/Youdahe123/youdaheDB/issues/14) |
| Traces: what a read or a write did and how long each step took, from the Rust library ([format](docs/trace.md)); scans are next | 🚧 in progress | [#104](https://github.com/Youdahe123/youdaheDB/issues/104) |
| MANIFEST — durable live-table set, atomic flush and compaction commits | ✅ built | [#8](https://github.com/Youdahe123/youdaheDB/issues/8) |
| WAL rotation — numbered segments, deleted after a flush commits | ✅ built | [#9](https://github.com/Youdahe123/youdaheDB/issues/9) |
| Bloom filters — one per SSTable, stable hash, checked before the index | ✅ built | [#5](https://github.com/Youdahe123/youdaheDB/issues/5) |
| Sparse block index — one entry per ~4 KiB block, one read per lookup | ✅ built | [#6](https://github.com/Youdahe123/youdaheDB/issues/6) |
| Leveled compaction — L0–L3, crash-safe id reservation, trivial moves | ✅ built | [#10](https://github.com/Youdahe123/youdaheDB/issues/10) |
| Frozen memtable — flush writes the file without blocking readers or other writers | ✅ built | [#12](https://github.com/Youdahe123/youdaheDB/issues/12) |
| Group commit — concurrent writers share one WAL frame and one fsync | ✅ built | [#18](https://github.com/Youdahe123/youdaheDB/issues/18) |
| Batch writes — `WriteBatch`, one fsync per batch, atomic per engine | ✅ built | [#70](https://github.com/Youdahe123/youdaheDB/issues/70) [#36](https://github.com/Youdahe123/youdaheDB/issues/36) |
| Background flush — no write does flush I/O; memory bounded at two memtables | ✅ built | [#16](https://github.com/Youdahe123/youdaheDB/issues/16) |
| Background compaction — merges without the engine lock, rate limit, L0 stop | ✅ built | [#17](https://github.com/Youdahe123/youdaheDB/issues/17) |
| TCP server — versioned binary protocol, paged scans, deadlines, loopback-only until auth | ✅ built | [#19](https://github.com/Youdahe123/youdaheDB/issues/19) |
| Configuration — TOML file + flags, validated at startup, `--print-config` | ✅ built | [#22](https://github.com/Youdahe123/youdaheDB/issues/22) |
| Authentication — SCRAM-SHA-256, std-only crypto, verifiers-only users file | ✅ built | [#117](https://github.com/Youdahe123/youdaheDB/issues/117) |
| Rust client library: typed errors, retry with backoff, connection pool | ✅ built | [#20](https://github.com/Youdahe123/youdaheDB/issues/20) |
| CLI client: one-shot and interactive, JSON output, exit codes for scripts | ✅ built | [#21](https://github.com/Youdahe123/youdaheDB/issues/21) |
| MCP server for AI agents: read tools, opt-in scoped writes, capped results, read-only users ([setup](docs/mcp.md)) | ✅ built | [#129](https://github.com/Youdahe123/youdaheDB/issues/129) |
| Graph storage: nodes and labelled edges as keys, atomic edge and cascade writes, streaming neighbours, multi-hop traversals with limits, REPL commands ([format](docs/graph.md)) | ✅ built | [#97](https://github.com/Youdahe123/youdaheDB/issues/97) [#98](https://github.com/Youdahe123/youdaheDB/issues/98) [#99](https://github.com/Youdahe123/youdaheDB/issues/99) |
| Raft consensus, sharding, transactions, SQL + Postgres wire protocol | 📐 designed | [#54](https://github.com/Youdahe123/youdaheDB/issues/54) [#55](https://github.com/Youdahe123/youdaheDB/issues/55) [#56](https://github.com/Youdahe123/youdaheDB/issues/56) [#57](https://github.com/Youdahe123/youdaheDB/issues/57) |

```bash
cargo test     # full suite
./test.sh      # layer-by-layer status
```

Every WAL write is `fsync`'d before it is acknowledged — `flush()` alone only reaches the OS page cache, which survives a process crash but not power loss. That `sync_all()` is also the single slowest line in the engine; group commit (#18) shares it across concurrent writers.

---

## Why Rust

The borrow checker eliminates whole classes of systems bugs — use-after-free, data races — at compile time rather than in production.

It does not solve coordination for you. When one thread serves reads while another flushes the MemTable to disk, Rust will not decide whether that handoff wants a `Mutex`, an `RwLock` or a channel; you still have to reason about the access pattern. What it does is make it far harder to turn a wrong answer into undefined behaviour. In Java or Python you find out in production. In Rust, many of those mistakes simply don't compile.

And no garbage collector means predictable latency. Halfway through flushing a MemTable or replaying a log is not where you want a GC pause.

---

## What building this teaches

Things no amount of `SELECT * FROM` will:

- **Why WALs exist** — sequential appends are fast, random writes are not
- **Why tombstones exist** — you cannot simply erase something when older copies live on disk
- **Why LSM-trees flush and compact** — memory is fast and finite, disk is slow and abundant, and reads degrade without maintenance
- **Why consensus is hard** — getting three machines to agree on anything, across crashes and partitions, is a genuinely difficult problem

Zero external dependencies. A `Cargo.toml`, the standard library, and a lot of binary serialization.

youdaheDB is not production-ready, and is not trying to be.

---

## About

**Youdahe Asfaw** — Computer Science at Gustavus Adolphus College. Distributed systems, infrastructure, reliability engineering. Founder of Docere; ML researcher; builds from-scratch replicas of tools like Docker and Kubernetes.

**[youdahe123.github.io](https://youdahe123.github.io/index.html)** · [LinkedIn](https://linkedin.com/in/youdaheasfaw)

---

<div align="center">
<a href="https://youdahedb.dev/home.html"><img src="docs/img/cta.png" alt="Distributed SQL, built in the open. youdahedb.dev" width="100%"></a>
</div>
