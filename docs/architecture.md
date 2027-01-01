# How youdaheDB works

The system design of youdaheDB: what each part does, what it promises, and why it's built that way. The [docs page](https://youdahedb.dev/docs.html) has the same parts as a map you can click through, with a drawing for each.

What runs today is one server on one machine. Everything under "Across machines" is planned, being built, or built and not connected yet; each part says which. Query traces cover reads from the Rust library only, after 0.1.9. Encryption (TLS) and a hosted cloud aren't built.

This describes the `main` branch. The latest release is 0.1.9, and what isn't in it yet is marked "after 0.1.9": backups, batch writes over the wire, and stopping a SELECT.

## The whole system

```mermaid
flowchart TB
  subgraph Clients
    app[Desktop app]
    sdk[SDKs and CLI]
    mcp[AI agents, MCP]
  end
  subgraph Server
    wire[Wire protocol] --> tcp[TCP server]
    login[Login] -.-> tcp
  end
  subgraph Models[Data models]
    docs[Documents] --- idx[Indexes]
    sql[SQL]
    graph_[Graph] --- walk[Traversals]
  end
  subgraph Engine
    commit[Group commit]
    threads[Locks and threads]
  end
  subgraph Storage
    wal[(Write-ahead log)]
    mem[Memtable]
    levels[(Levels L0 to L3)]
    manifest[(MANIFEST)]
    backup[(Backup folder, after 0.1.9)]
  end
  env[Files, clock, randomness, threads: one interface]
  subgraph Later[Across machines, not connected yet]
    raft[Raft]
    ring[Hash ring]
    txn[Transactions]
    pg[Postgres protocol]
  end
  Clients --> Server --> Models --> Engine
  commit -->|1. log and fsync| wal
  commit -->|2. then memory| mem
  mem -->|flush| levels
  levels --- manifest
  levels -->|copy| backup
  Storage --> env
```

## A write, from your code to the disk

```mermaid
sequenceDiagram
  participant C as Client
  participant S as Server thread
  participant L as Group leader
  participant W as Write-ahead log
  participant M as Memtable
  C->>S: PUT, with a request id
  S->>L: join the queue
  Note over L: takes everything queued
  L->>W: one frame
  W->>W: fsync
  L->>M: apply, now readers can see it
  L-->>S: done
  S-->>C: OK
```

Three things follow from this order:

- A crash before the fsync may lose the write, and nobody was told it was saved.
- A crash after the fsync and before OK may keep the write. The client doesn't know either way, which is why a retry must be safe. Most writes end up the same when repeated; inserts and SQL are sent once.
- Readers never see a write that a crash could take back.

## A read

```mermaid
flowchart LR
  get[get key] --> a[Active memtable]
  a -->|not here| f[Frozen memtable]
  f -->|not here| l0[L0, newest file first]
  l0 -->|not here| l1[L1 to L3, one file each]
  l1 -->|not here| none[No such key]
  a & f & l0 & l1 -->|value or deleted| done[Answer]
```

The first answer wins, because each step holds older data than the one before it. "Deleted" is an answer. Before a file is read, its Bloom filter gets to rule it out.

In the Rust library, after 0.1.9, `get_traced` returns the same answer with a list of these steps and how long each took ([docs/trace.md](trace.md)). A plain `get` is compiled without it. Writes, scans and the wire protocol have no traces yet.

A log of slow requests is being built ([issue #108](https://github.com/Youdahe123/youdaheDB/issues/108)). Its store is written and tested, but not connected: no server records into it, and there is no way to read one yet. The store ([src/slowlog.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/slowlog.rs)) works like this:

- Requests are grouped by shape. For SQL that is the parsed statement with `?` for every value, so the log never holds the values. Collection and column names do appear.
- Each shape has counts for the last hour, in 5-minute buckets. Up to 256 shapes are counted by name, and the rest together under the kind of request.
- Full entries, with their steps, stay while they fit in a fixed amount of memory. When it is full, the shape using the most loses its oldest entry first, but not its slowest of the last hour. So one busy query can't push out the others.
- It is in memory only, so a restart empties it.

## Memory to disk, and what a crash leaves

```mermaid
flowchart LR
  freeze[Freeze the memtable] --> write[Write and fsync a new file] --> list[Add it to MANIFEST] --> old[Delete the old log]
```

| Crash after | On the next start |
|---|---|
| freezing | the log still has everything, so it's replayed |
| writing the file | the file isn't in MANIFEST, so it's deleted, and the log is replayed |
| MANIFEST | the file is live, and the old log is no longer needed |
| deleting the log | nothing to do |

Merging files works the same way: new files first, then one MANIFEST line that swaps old for new, then the deletes.

## Many writes at once

*After 0.1.9.* `WRITE_BATCH`, new in protocol version 4, carries up to 10,000 puts, deletes, document upserts and document deletes in one message of about 4 MiB. The server checks them all, adds the index entries, and hands the engine one batch. That is one log frame and one fsync, so a crash or an error leaves all of it or none. An older server speaks version 3 at most, and the client says so instead of splitting the batch.

It isn't a transaction: nothing in a batch can depend on what is already stored.

## Stopping a SELECT

*After 0.1.9.* A SELECT reads its collection in pages of up to 256 rows. Before each page the server looks at the connection, and if the client has closed it, the query stops and no answer is sent.

What it can't do:

- interrupt one page, however long. A page that crosses many recently deleted rows can take a while.
- notice a client that vanished without closing, or one that has already sent another request behind the SELECT.
- stop a write. Writes always finish.

Servers up to 0.1.9 run the SELECT to its end.

## Backup and restore

*After 0.1.9.*

```mermaid
flowchart LR
  flush[Flush memory] --> copy[Copy every live table and fsync it] --> check[Read each copy back] --> list[Write BACKUP, the list]
```

The list is the moment it becomes a backup. A folder without one was cut short, and is refused. Restoring goes the other way: check the whole backup, mark the new folder as unfinished, copy the tables, and write the real MANIFEST last. It never writes over a database.

Tables never change, so nothing has to stop while they're copied. A merge that replaces one leaves the file in place until the backup ends, which can take the database to twice its size. The command needs the server stopped; `Engine::backup` works while the database is in use. Logins aren't in a backup, and it isn't encrypted.

Not built: a backup of a running server over the network, copying only what changed, and restoring to a point in time.

## File formats

All numbers are little-endian. Checksums are CRC-32, and in the log they're mixed with a random number that belongs to the file.

| What | Layout |
|---|---|
| Log frame | `[head_crc][count][body_len][body_crc][body]` |
| Record | `[head_crc][key_len][val_len][body_crc][key][value]` |
| SSTable | `[header][records][index][filter][crc][filter_offset][index_offset]` |
| Backup list | text: `next`, `log`, one `table <id> <level> <size> <sha256>` line per table, then the SHA-256 of those lines |

## Keys

Documents, indexes and graphs are ordinary keys that start with a zero byte, a range the plain key-value calls refuse. That's why one batch can change a document and its indexes together.

| What | Key |
|---|---|
| document | `\0d\0<collection>\0<id>` |
| index entry | `\0i\0<collection>\0<generation>\0<value><id>` |
| graph node | `\0gn\0<graph>\0<id>` |
| edge, going out | `\0ge\0<graph>\0<src>\0<label>\0<dst>` |
| edge, coming in | `\0gr\0<graph>\0<dst>\0<label>\0<src>` |

## Part by part

<!-- parts: written by scripts/architecture-doc.mjs from web/docs-parts.js; don't edit by hand -->

### What runs on it

#### Benchmark

*An example you can run.* Hammers the engine with a mix of reads and writes, and can aim the same work at Redis.

1. A seed picks the keys and values, so two runs do exactly the same work.
2. Reads and writes go straight to the engine.
3. It reports operations per second, and how long the slowest ones took.

The mix matters more than the headline number. Mostly reads is fast because memory answers. Mostly writes is held to the speed of the disk.

| | |
|---|---|
| Half reads | 610 a second |
| 95% reads, popular keys | 6,254 a second |
| Measured with | one client, on an M5 MacBook Air |

[src/bin/bench.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/bin/bench.rs) · [docs/contention.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/contention.md)

#### Crash test

*Runs on every change.* Writes as fast as it can, gets killed halfway, and then has to prove nothing it promised is missing.

1. A child process writes keys and prints each one after the engine says OK.
2. The test kills it at some moment it can’t prepare for.
3. It opens the folder again and looks for every key that was printed.

A database’s one unbreakable promise is that OK means saved. Tests that shut down politely never check it.

| | |
|---|---|
| Runs | on every change |
| Also done for | graphs |

[tests/crash_recovery.rs](https://github.com/Youdahe123/youdaheDB/blob/main/tests/crash_recovery.rs) · [src/bin/crash_writer.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/bin/crash_writer.rs)

#### Local projects

*Runs today.* Make a project in the desktop app and you have a database: a folder of your own, with a server looking after it.

1. Create a project, and the app starts a server for its folder.
2. Browse and edit documents, or write SQL.
3. Connect your own code to the same server with one line.

Trying a database shouldn’t begin with installing a server and editing a config file.

| | |
|---|---|
| Runs on | Mac, Windows, Linux |
| Needs | nothing else installed |

[app/README.md](https://github.com/Youdahe123/youdaheDB/blob/main/app/README.md)

#### Friend graph

*An example you can run.* The example from the app’s guide: people as nodes, “knows” as edges, and a question a table is bad at.

1. Save the people as nodes in a graph called friends.
2. Join them with edges labelled knows.
3. Ask what’s within two hops of Ada, and get each person with the path that led there.

In tables, every extra hop is another join. Here it’s another short read from where the last one ended.

| | |
|---|---|
| Hops | up to 16 |
| Follow edges | out, in or both |

[app/README.md](https://github.com/Youdahe123/youdaheDB/blob/main/app/README.md) · [docs/graph.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/graph.md)

#### App backend

*An example you can run.* The first program most people write: make a table, save a person, ask for everyone over 18.

1. The client connects, and agrees on a protocol version with the server.
2. The upsert is on disk before the call returns.
3. The SELECT reads the collection and sends back at most ten rows.

It’s the same program in both languages, so you can compare them line by line.

| | |
|---|---|
| Languages | TypeScript, Python |
| Lines of SQL | two |

[examples/node/main.ts](https://github.com/Youdahe123/youdaheDB/blob/main/examples/node/main.ts) · [examples/python/main.py](https://github.com/Youdahe123/youdaheDB/blob/main/examples/python/main.py)

#### Agent memory

*Runs today.* An agent can look things up in your database, follow connections, and write only if you let it.

1. The agent starts youdahedb-mcp and reads the list of tools.
2. It finds documents, then follows edges between them.
3. What it learns can go back in as documents, if you allowed writes.

Documents hold what an agent knows, and a graph holds how those things relate. Here they’re in one place, behind one set of permissions.

| | |
|---|---|
| Tools | 11 read, 10 write |
| Largest answer | 64 KiB unless you raise it |

[docs/mcp.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/mcp.md) · [src/mcp.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/mcp.rs)

### Clients

#### Desktop app

*Runs today.* A window onto a database, with the server built in. Open it and you have a running youdaheDB.

1. The app starts the bundled server on your own machine, on a private loopback port.
2. Each click becomes a command to the Rust side, which sends it over the same protocol every client uses.
3. Close the app and the data stays in your project folder, readable by the standalone server too.

The window has no network access of its own. If a page inside it were ever tricked, it still couldn’t reach the internet.

| | |
|---|---|
| Built with | Tauri |
| Runs on | Mac, Windows, Linux |

[app/README.md](https://github.com/Youdahe123/youdaheDB/blob/main/app/README.md) · [issue #140](https://github.com/Youdahe123/youdaheDB/issues/140)

#### SDKs and CLI

*Runs today.* Libraries that speak to the server from your code, and a command line for everything else.

1. Connect, agree on a protocol version, and log in if the server has users.
2. If the network fails or the server says it’s busy, wait a random, growing time and try again on a new connection.
3. Give up after a few tries with an error that says what kind of problem it was.

Most writes end up the same when repeated, so they are retried. The catch: a repeated write can overwrite a newer value that someone else wrote in between. Inserts and SQL are sent once, because a second try could give a different answer.

| | |
|---|---|
| Tries | Rust 5, Python and TypeScript 3 |
| CLI output | text or JSON |
| Checked by | one shared test script |

[src/client.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/client.rs) · [sdk/](https://github.com/Youdahe123/youdaheDB/tree/main/sdk) · [issue #20](https://github.com/Youdahe123/youdaheDB/issues/20)

#### AI agents (MCP)

*Runs today.* Lets Claude and other agents use the database as a set of tools, with limits you control.

1. The agent starts youdahedb-mcp as a child process and asks what tools it has.
2. Each tool call becomes an ordinary request, logged in as a user you made for the agent.
3. Answers are cut at the cap, so an agent can’t pull the whole database into its context.

Agents get things wrong. Making it read-only on the server means a mistake, or a bad prompt, can’t change your data.

| | |
|---|---|
| Tools | 11 read, 10 write |
| Transport | JSON-RPC over stdio |

[docs/mcp.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/mcp.md) · [src/mcp.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/mcp.rs) · [issue #129](https://github.com/Youdahe123/youdaheDB/issues/129)

### Server

#### Wire protocol

*Runs today.* The language clients and the server speak: small binary messages, each with its length up front.

1. The first message says which versions the client speaks. The server picks the newest one both know.
2. Requests can be sent back to back without waiting. Answers come in the same order.
3. A length over the limit is refused before any memory is set aside for it.
4. A batch is saved with one fsync, all of it or none. If one write in it is bad, the error names it and nothing is written. It needs version 4, which ships after 0.1.9.

The version is agreed first because adding one later, once people have clients, breaks them.

| | |
|---|---|
| Versions | 1 to 4; release 0.1.9 speaks 1 to 3 |
| Largest key | 64 KiB |
| Largest value | 4 MiB |
| Largest batch | 10,000 writes, about 4 MiB |
| Before login | 4 KiB per message |

[docs/protocol.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/protocol.md) · [src/wire.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/wire.rs) · [src/docs/batch.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/docs/batch.rs) · [issue #19](https://github.com/Youdahe123/youdaheDB/issues/19) · [issue #212](https://github.com/Youdahe123/youdaheDB/issues/212)

#### TCP server

*Runs today.* Accepts connections and answers each one’s requests in order, without letting any of them hog the machine.

1. A new connection gets its own thread and five seconds to say hello.
2. Before reading a large message, the thread reserves room in the shared budget.
3. Every read and write has a deadline, so sending one byte a minute can’t hold a connection open.
4. On shutdown, requests in progress get a second to finish.

The server only listens on your own machine by default, because traffic isn’t encrypted yet.

| | |
|---|---|
| Connections | 256 at once |
| Idle limit | 5 minutes |
| Address | 127.0.0.1:7878 |

[src/server.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/server.rs) · [docs/config.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/config.md) · [issue #19](https://github.com/Youdahe123/youdaheDB/issues/19)

#### Login

*Runs today.* Proves you know the password without ever sending it, using the same method as Postgres.

1. The users file holds values that can check a password but can’t be turned back into it.
2. An unknown name gets a made-up salt, the same one every time, so nobody can tell which names exist.
3. Any failure gets the same answer after one second.

The server refuses to start if other people on the machine can read the users file.

| | |
|---|---|
| Hash rounds | 100,000 |
| Logging in at once | 64, or 8 per address |
| Time limit | 5 seconds |

[src/scram.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/scram.rs) · [src/users.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/users.rs) · [src/crypto.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/crypto.rs) · [issue #117](https://github.com/Youdahe123/youdaheDB/issues/117)

### Data models

#### Documents

*Runs today.* Stores JSON objects by collection and id. Underneath, each one is a single key.

1. Check that the text is a valid JSON object, and store it in one tidy form.
2. Take the lock chosen by this document’s name, so two edits can’t trample each other.
3. Read, change and write as one batch: the document and its index entries land together or not at all.

Keys that start with a zero byte are reserved, so documents can never collide with your own key-value data.

| | |
|---|---|
| Largest document | 4 MiB |
| Id | 1 to 512 bytes |
| Locks | 64 |

[src/docs.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/docs.rs) · [src/json.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/json.rs) · [issue #127](https://github.com/Youdahe123/youdaheDB/issues/127)

#### Indexes

*Runs today.* Keeps a second, sorted list of a field’s values, so finding by that field doesn’t read every document.

1. Each write updates the document and its index entries in the same batch.
2. A find jumps to the first matching entry and reads forward until the value stops matching.
3. It then re-checks each document, because very long values are shortened in the index.

Each index gets a new number. An old index that’s still being cleaned up can’t mix with a new one on the same field.

| | |
|---|---|
| Works on | text, numbers, true/false, null |
| Entries per document | up to 2,000 |

[src/docs/index.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/docs/index.rs) · [src/docs/enc.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/docs/enc.rs) · [issue #128](https://github.com/Youdahe123/youdaheDB/issues/128)

#### SQL

*Runs today.* Everyday SQL over your collections: create, insert, select, update and delete.

1. Values go in separately from the statement, so text from a user can’t turn into SQL.
2. The scan reads the collection in pages and keeps only the best rows it needs.
3. The answer says how many rows were read, so a slow query is easy to spot.
4. A syntax error says where it is, like “line 1, column 8”. After 0.1.9, so does any other error about one place, such as an unknown column.
5. After 0.1.9, closing the connection stops a running SELECT before its next page. A page that has to cross many recently deleted rows can’t be interrupted. Writes always finish.

No joins, totals or transactions yet. For large collections, use an index through the SDK’s find.

| | |
|---|---|
| Rows returned | up to 1,000 |
| Rows read | up to 1 million |
| Result | up to 4 MiB |

[docs/sql.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/sql.md) · [src/docs/sql.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/docs/sql.rs) · [issue #135](https://github.com/Youdahe123/youdaheDB/issues/135)

#### Graph

*Runs today.* Things and how they relate. Every edge is stored twice, so you can follow it from either end.

1. Adding an edge locks both ends and checks that both nodes exist.
2. Both keys go in one batch, so a crash can’t leave half an edge.
3. Removing a node also removes every edge that names it, in the same batch.

A node’s edges sit next to each other on disk. Reading neighbours is one read forward, not a search per edge.

| | |
|---|---|
| Node id | 1 to 512 bytes |
| Remove at once | about 100,000 edges |

[docs/graph.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/graph.md) · [src/graph.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/graph.rs) · [issue #97](https://github.com/Youdahe123/youdaheDB/issues/97)

#### Traversals

*Runs today.* Walks outward from one node, hop by hop, with a hard limit on how much work it may do.

1. Each hop can pick a direction, a label, or both.
2. Match a pattern of exact hops, or collect everything within reach, each node once.
3. When a limit is hit, you get what was found so far, marked as cut short, with the reason.

It reads a page of edges at a time and lets go of the lock in between, so a long walk never blocks writers. The price: it isn’t a frozen picture of one moment.

| | |
|---|---|
| Hops | 1 to 16 |
| Edge limit | up to 1 million |
| Time limit | up to 60 seconds |

[src/graph/traverse.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/graph/traverse.rs) · [docs/graph.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/graph.md) · [issue #99](https://github.com/Youdahe123/youdaheDB/issues/99)

### Engine

#### Group commit

*Runs today.* Writers that arrive together share one trip to the disk, the slowest step there is.

1. A write joins the queue. If nobody is leading, it becomes the leader.
2. The leader takes everything queued and writes it as one frame with one fsync.
3. Only after that is the data added to memory, and every writer in the group hears OK.

There’s no waiting window. A lone writer pays for exactly one fsync, and a crowd shares it.

| | |
|---|---|
| Group size | up to 512 writes or about 1 MiB |
| If the fsync fails | the whole group fails |

[src/engine.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/engine.rs) · [issue #18](https://github.com/Youdahe123/youdaheDB/issues/18) · [issue #70](https://github.com/Youdahe123/youdaheDB/issues/70)

#### Locks and threads

*Runs today.* Many readers and one writer at a time, with the slow jobs moved to threads of their own.

1. A write that fills the memtable asks the flush thread to run and carries on.
2. The thread freezes that memtable under the lock, then writes it out without the lock.
3. If files pile up faster than they can be merged, writers wait. That keeps memory and reads under control.

Locks are always taken in the same order, so two threads can never end up waiting for each other forever.

| | |
|---|---|
| Memory | two memtables at most |
| Writers wait at | 12 unmerged files |

[src/engine.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/engine.rs) · [docs/contention.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/contention.md) · [issue #16](https://github.com/Youdahe123/youdaheDB/issues/16) · [issue #17](https://github.com/Youdahe123/youdaheDB/issues/17)

### Storage

#### Write-ahead log

*Runs today.* Every write goes to the end of this file, and is forced onto the disk, before you hear OK.

1. Writes are packed into a frame with a checksum over its contents and lengths.
2. fsync returns only when the drive says the bytes are stored.
3. If an fsync ever fails, the log refuses all writes until you reopen. After a failure, nobody can be sure what’s on the disk.

The checksum mixes in a random number unique to the file. Old bytes, or a copy inside someone’s value, can’t pass for a real record.

| | |
|---|---|
| New file after | 1 MiB |
| Turn off fsync | not possible |

[src/wal.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/wal.rs) · [src/record.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/record.rs) · [issue #9](https://github.com/Youdahe123/youdaheDB/issues/9)

#### Memtable

*Runs today.* The latest writes, sorted, in memory. The first place every read looks.

1. A lookup gives one of three answers: found, deleted, or not here.
2. Deleting writes a marker instead of removing the key, because an older file may still hold the value.
3. “Deleted” ends the search. Only “not here” moves on to the next layer.

It’s kept sorted so that saving it is one straight walk from the first key to the last.

| | |
|---|---|
| Frozen at | 4 MiB (you can change it) |
| In memory | two at most |

[src/memtable.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/memtable.rs) · [issue #12](https://github.com/Youdahe123/youdaheDB/issues/12) · [issue #22](https://github.com/Youdahe123/youdaheDB/issues/22)

#### SSTable file

*Runs today.* A sorted file that is written once and never edited. Most of your data lives in these.

1. On open, only the index and the filter are kept in memory.
2. To find a key: ask the filter, search the index, read that one block.
3. The lengths have their own checksum. A single flipped bit there would otherwise throw off every record after it.

Files that never change need no locks to read, and can’t be half-updated by a crash.

| | |
|---|---|
| Block | 4 KiB |
| File size after a merge | about 2 MiB |
| Damage | an error, never a guess |

[src/sstable.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/sstable.rs) · [src/record.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/record.rs) · [issue #6](https://github.com/Youdahe123/youdaheDB/issues/6)

#### Bloom filters

*Runs today.* A few bits per key that can say “definitely not in this file”, so most files are never touched.

1. Writing a file: hash each key to 7 positions and set those bits.
2. Reading: hash the key the same way and check those positions.
3. Any zero means skip. With 10 bits per key, roughly 1 miss in 100 gets a needless look.

The hash must be the same forever, because the filter is saved in the file. Rust’s default hash changes on every run and would hide data you have.

| | |
|---|---|
| Bits per key | 10 |
| Positions checked | 7 |
| False “no” | never |

[src/bloom.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/bloom.rs) · [issue #5](https://github.com/Youdahe123/youdaheDB/issues/5)

#### Levels and compaction

*Runs today.* Files are merged downward in the background, which drops old versions and keeps reads short.

1. Four files in L0 set off a merge with the L1 files they overlap.
2. When a level is over its size, one file moves down: the one that drags along the least data.
3. The merge reads all inputs in order, like zipping sorted lists, and the newest version wins.

A delete marker can go only when no deeper level could still hold that key. Drop it too early and the deleted value comes back.

| | |
|---|---|
| Levels | L0 to L3 |
| Each is | 10 times the last |
| Writers wait at | 12 files in L0 |

[src/lsm.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/lsm.rs) · [src/merge.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/merge.rs) · [src/rate.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/rate.rs) · [issue #10](https://github.com/Youdahe123/youdaheDB/issues/10) · [issue #17](https://github.com/Youdahe123/youdaheDB/issues/17)

#### MANIFEST

*Runs today.* The list of which files are live. A file that isn’t on it doesn’t exist, whatever is in the folder.

1. Write the new files and fsync them.
2. Append one line: these files in, those files out.
3. Only then delete the old files.

An empty log file is fine after a crash. An empty MANIFEST would mean “no data”, so it refuses to open instead.

| | |
|---|---|
| Rewritten after | 1,000 changes |
| Replaced by | a rename, all at once |

[src/manifest.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/manifest.rs) · [issue #8](https://github.com/Youdahe123/youdaheDB/issues/8)

#### Crash recovery

*Runs today.* What happens when it opens after a crash: every write you were told was saved is there.

1. Take a lock, so two programs can’t open the same folder.
2. Load the live files, delete leftovers, and replay the logs that are still needed.
3. Make a fresh copy of the newest log before trusting it, because the system may only have it in memory.
4. If the disk itself is lost, the log is lost with it. That’s what a backup is for (after 0.1.9).

It’s tested by killing a real process over and over in the middle of writes, then checking every write that got an OK.

| | |
|---|---|
| Space needed to open | usually about 1 MiB |

[src/lsm.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/lsm.rs) · [src/wal.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/wal.rs) · [tests/](https://github.com/Youdahe123/youdaheDB/tree/main/tests)

#### Backup and restore

*Built, ships after 0.1.9.* Copies the whole database into a folder that can be checked, kept somewhere else, and turned back into a database.

1. Save what’s in memory to a table, and note which tables are live. A merge that replaces one leaves the file alone until the copy is done.
2. Copy each table with its SHA-256, then read the copy back. A table that is already damaged stops the backup, so it can’t quietly replace a good one.
3. Write the BACKUP list last. It names every table with its level, size and SHA-256.
4. A restore checks the whole backup first. It never writes over a database.

Tables never change once written, so they can be copied while the database is in use. The cost is space: replaced tables stay until the backup ends, so the database can take up to twice its size. Backing up a running server over the network, copying only what changed, and going back to a point in time aren’t built.

| | |
|---|---|
| Ships | after 0.1.9 |
| The command | needs the server stopped |
| From Rust | works while the database is in use |
| Size | about that of the tables |
| Encrypted | no |

[docs/backup.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/backup.md) · [src/backup.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/backup.rs) · [issue #48](https://github.com/Youdahe123/youdaheDB/issues/48)

### Foundation

#### The operating system, behind one door

*Runs today.* The engine reaches files, the clock and randomness through one small interface, so tests can replace all of it.

1. A test picks a number, and everything random follows from it.
2. It pulls the plug at write 1, then at write 2, then at write 3, and checks the data each time.
3. A failure can be replayed exactly by using the same number.

Bugs in storage show up once in a million runs. Being able to replay that one run is the difference between fixing it and guessing.

| | |
|---|---|
| Dependencies | none, only Rust’s standard library |

[src/env.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/env.rs) · [src/env/mem.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/env/mem.rs) · [issue #71](https://github.com/Youdahe123/youdaheDB/issues/71)

### Across machines

#### Postgres protocol

*Planned.* The plan: speak Postgres’s own protocol, so existing tools connect without knowing the difference.

1. Today: a small SQL dialect over our own protocol.
2. Next: the Postgres protocol in front of it.
3. Then: a planner that chooses indexes by cost.

Joining the tools people already use is worth more than any single feature.

| | |
|---|---|
| Status | planned |

[issue #57](https://github.com/Youdahe123/youdaheDB/issues/57)

#### Transactions

*Planned.* The plan: keep several versions of each value, so a reader sees one moment while writers carry on.

1. Store a time with every value and keep the versions someone is still reading.
2. Check at commit whether anyone changed what you read.
3. Ask every shard before committing across them.

This changes the file format, merging and reading all at once. It waits until crash tests can catch a mistake.

| | |
|---|---|
| Status | planned |

[issue #56](https://github.com/Youdahe123/youdaheDB/issues/56) · [issue #37](https://github.com/Youdahe123/youdaheDB/issues/37)

#### Hash ring

*Built, not connected.* Decides which machine a key belongs to, in a way that moves little when a machine joins or leaves.

1. Hash each machine’s name 256 times to place it around the circle.
2. Hash the key and walk clockwise to the next place.
3. Ties are settled by name, so the order machines joined in doesn’t matter.

With plain “hash modulo machines”, adding one machine would move almost every key.

| | |
|---|---|
| Status | built and tested, not used yet |
| Places per machine | 256 |

[docs/hash-ring.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/hash-ring.md) · [src/hash_ring.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/hash_ring.rs) · [issue #55](https://github.com/Youdahe123/youdaheDB/issues/55)

#### Raft

*Being built.* Keeps the same log on several machines, so losing one loses nothing. Being built now.

1. A follower that hears nothing for 150 to 300 ms asks for votes. A majority makes it the leader.
2. Votes and entries are fsynced before anyone is told about them.
3. The leader finds where a follower’s log parts from its own, one term at a time, and repairs it from there.

It isn’t connected to the engine yet, so today your data lives on one machine. It’s tested on simulated clusters with lost messages, cut links and power loss in the middle of a write.

| | |
|---|---|
| Status | being built |
| Heartbeat | every 50 ms |
| Election | after 150 to 300 ms of silence |

[docs/raft.md](https://github.com/Youdahe123/youdaheDB/blob/main/docs/raft.md) · [src/raft/node.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/raft/node.rs) · [src/raft/storage.rs](https://github.com/Youdahe123/youdaheDB/blob/main/src/raft/storage.rs) · [issue #54](https://github.com/Youdahe123/youdaheDB/issues/54)

<!-- /parts -->

## Keeping this true

A change to a format, a limit, the protocol or failure behaviour updates the design in the same pull request:

1. Edit the part in `web/docs-parts.js`: its text, its numbers and its drawing.
2. Run `node scripts/architecture-doc.mjs`, which rewrites the section above.
3. If the change moves the boxes or the order of a write, edit the diagrams here and the map in `web/docs-map.js`.
4. Run `node --test beta/docs.test.mjs`.

A part's `status` is `run` (works today), `next` (finished, in no release yet), `built` (tested, not connected), `wip` or `plan`. It moves to `run` only when a user can use it.
