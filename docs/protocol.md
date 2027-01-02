# youdaheDB wire protocol, versions 1 to 4

The server (`youdahedb-server`, [#19](https://github.com/Youdahe123/youdaheDB/issues/19)) speaks a binary request/response protocol over TCP. Version 2 adds [JSON documents](#documents) ([#127](https://github.com/Youdahe123/youdaheDB/issues/127)), version 3 [graphs](#graphs) ([#147](https://github.com/Youdahe123/youdaheDB/issues/147)) and version 4 [batch writes](#batch-writes) ([#212](https://github.com/Youdahe123/youdaheDB/issues/212)); everything else is the same in all four. Releases from 0.1.10 on speak all four; 0.1.9 speaks 1 to 3. [`src/wire.rs`](../src/wire.rs) implements it for the server and for clients.

## Frames

Every message, in both directions, is one frame:

```
[len: u32][kind: u8][flags: u8][id: u32][body: len - 6 bytes]
```

- All integers are little-endian.
- `len` counts every byte after itself, so it is at least 6.
- `flags` is reserved and must be 0. A request with any flag set is answered `BAD_REQUEST`.
- `id` is chosen by the client. The response to a request carries the same id. The server answers requests on a connection one at a time, in the order they arrived, so a client may send several before reading (pipelining) and match answers by id. A client that keeps sending without reading will fill the socket buffers: the server's write deadline then passes and it closes the connection.
- A request frame longer than **4096 bytes** before the handshake, or **4 MiB + 64 KiB + 256** after it, is refused. So is one shorter than its header. The server answers `TOO_LARGE` or `BAD_FRAME` and closes, because it can no longer tell where the next frame starts.
- A response frame is at most **4 MiB + 128 KiB + 1 KiB** (`wire::MAX_RESPONSE_FRAME`): the largest SCAN page, one largest row plus a cursor as long as a largest key. Clients read responses with that cap.

Inside a body:

| type | encoding |
|---|---|
| `u8`, `u16`, `u32` | little-endian |
| `str` | `[len: u32][len bytes of UTF-8]` |
| `opt str` | `u8` 0 (absent) or 1 (present), then a `str` if present |

A body with a field cut short, a string length past the end, invalid UTF-8, a presence byte other than 0 or 1, or bytes left over after the last field is answered `BAD_REQUEST`. The connection stays open, because the frame boundary was intact.

## Connecting

1. The client sends **Hello**:
   - magic `YDB\0` (4 bytes)
   - `min_version: u16`, `max_version: u16`, the range of versions the client speaks
   - `capabilities: u32`, reserved, send 0
   - `mechanism: str`, how the client will authenticate
2. If the mechanism is `SCRAM-SHA-256`, the client logs in with AUTH frames (see [Logging in](#logging-in)).
3. The server answers **Welcome** (`version: u16`, `capabilities: u32`), with the highest version both sides speak: `min(max_version, 4)`, if that is at least `min_version` and at least 1. The connection speaks that version until it closes. The Welcome carries the Hello's id. With no version in common the server answers `UNSUPPORTED_VERSION` and closes.
4. Any request other than AUTH before a Welcome is answered `HANDSHAKE_REQUIRED`, and the server closes. Every error during the handshake closes the connection, `BAD_REQUEST` included (a bad magic, a truncated Hello, flags set).

A server offers exactly one mechanism:
- **`NONE`**, when it has no users file. Nobody logs in.
- **`SCRAM-SHA-256`**, when it has one. `NONE` is then refused.

Asking for the mechanism the server doesn't offer is answered `AUTH_FAILED`, and the server closes.

The whole handshake, the login included, must finish within 5 s of connecting.

## Logging in

SCRAM-SHA-256 ([RFC 5802](https://www.rfc-editor.org/rfc/rfc5802), [RFC 7677](https://www.rfc-editor.org/rfc/rfc7677)) is the mechanism Postgres uses. The server stores only verifiers, never passwords. Both sides prove they know the password: the client with its proof, the server with its signature.

```
C: HELLO      {mechanism: "SCRAM-SHA-256"}
C: AUTH       n,,n=<user>,r=<client nonce>                  client-first
S: AUTH_REPLY r=<client nonce><server nonce>,s=<salt>,i=<iterations>
C: AUTH       c=biws,r=<both nonces>,p=<proof>              client-final
S: AUTH_REPLY v=<server signature>                          server-final
S: WELCOME
```

- **Pipelining:** the client may send the Hello and the first AUTH together.
- **Frame ids:** each AUTH_REPLY carries its AUTH's id. The WELCOME carries the Hello's.
- **Message bodies:** each AUTH and AUTH_REPLY body is one `str`, the SCRAM message, at most 4 KiB per frame.

**What this server accepts.** It is stricter than the RFC:
- **No channel binding.** The gs2 header must be exactly `n,,`, so `c=` is always `biws`. `y,,` is refused as well; that's a deliberate deviation, because a server without channel binding should accept it. An authorization identity (`a=`) and extensions (`m=`, or any attribute past the ones shown) are refused too.
- **User names** are `[A-Za-z0-9_.-]`, 1 to 64 bytes, not starting with `-`, so they never need escaping. Passwords are printable ASCII. So no SASLprep is needed.
- **The client nonce** is 18 to 256 printable ASCII bytes without `,`. The server appends 32 of its own (24 random bytes, base64).
- **Iterations:** one count for every user, set when the users file is created; 100,000 by default. A client should refuse a count below 4096, and above what it is willing to compute.

**When a login fails** for any reason (wrong password, unknown user, a malformed or tampered message, a replay), the answer is the same `AUTH_FAILED` "authentication failed", sent after 1 s, and the connection closes.
- An unknown user gets a made-up salt. That salt stays the same for the same name across restarts, and it has the file's iteration count.
- So neither the answer nor its timing tells whether a name exists.

**The client must check `v=`** before it trusts the Welcome. A client that asked for SCRAM-SHA-256 and gets a WELCOME without a verified `v=` must treat it as an attack and close. Otherwise a fake server could simply skip the login.

**Limits.** With users configured, the server caps the connections still logging in:
- 64 in all;
- 8 from one IPv4 address or IPv6 /64.

One more is answered `BUSY` and closed. Retry with backoff.

## Requests

| kind | name | body | success response |
|---|---|---|---|
| `0x01` | HELLO | see above | WELCOME |
| `0x02` | PING | – | PONG |
| `0x03` | GET | `key: str` | VALUE |
| `0x04` | PUT | `key: str`, `value: str` | OK |
| `0x05` | DELETE | `key: str` | OK |
| `0x06` | SCAN | `start: opt str`, `end: opt str`, `limit: u32` | ROWS |
| `0x07` | AUTH | `data: str`, a SCRAM message; only between Hello and Welcome (afterwards `BAD_REQUEST`) | AUTH_REPLY |
| `0x08` | WRITE_BATCH | see [Batch writes](#batch-writes) | OK |
| `0x10` | DOC_INSERT | `collection: str`, `id: str`, `doc: str` | OK |
| `0x11` | DOC_GET | `collection: str`, `id: str` | VALUE |
| `0x12` | DOC_REPLACE | `collection: str`, `id: str`, `doc: str` | OK |
| `0x13` | DOC_UPSERT | `collection: str`, `id: str`, `doc: str` | OK |
| `0x14` | DOC_PATCH | `collection: str`, `id: str`, `patch: str` | VALUE (the patched document) |
| `0x15` | DOC_DELETE | `collection: str`, `id: str` | OK |
| `0x16` | DOC_SCAN | `collection: str`, `after: opt str`, `limit: u32` | ROWS |
| `0x17` | COLLECTIONS | `after: opt str`, `limit: u32` | ROWS |
| `0x18` | CREATE_INDEX | `collection: str`, `path: str` | OK |
| `0x19` | DROP_INDEX | `collection: str`, `path: str` | OK |
| `0x1A` | INDEXES | `collection: str` | ROWS |
| `0x1B` | FIND | `collection: str`, `path: str`, `op: u8`, condition, `after: opt str`, `limit: u32` | ROWS |
| `0x20` | GRAPH_ADD_NODE | `graph: str`, `id: str`, `props: str` | OK |
| `0x21` | GRAPH_NODE | `graph: str`, `id: str` | VALUE |
| `0x22` | GRAPH_REMOVE_NODE | `graph: str`, `id: str` | OK |
| `0x23` | GRAPH_ADD_EDGE | `graph: str`, `src: str`, `label: str`, `dst: str`, `props: str` | OK |
| `0x24` | GRAPH_EDGE | `graph: str`, `src: str`, `label: str`, `dst: str` | VALUE |
| `0x25` | GRAPH_REMOVE_EDGE | `graph: str`, `src: str`, `label: str`, `dst: str` | OK |
| `0x26` | GRAPH_NEIGHBOURS | `graph: str`, `id: str`, `dir: u8` (0 out, 1 in), `label: opt str`, `after: opt str`, `limit: u32` | ROWS |
| `0x27` | GRAPHS | `after: opt str`, `limit: u32` | ROWS |
| `0x28` | GRAPH_NODES | `graph: str`, `after: opt str`, `limit: u32` | ROWS |
| `0x29` | GRAPH_TRAVERSE | see [Traversals](#traversals) | TRAVERSAL |
| `0x7F` | STARTTLS | reserved | – |

Kinds `0x10`–`0x1B` need version 2, kinds `0x20`–`0x29` version 3, and kind `0x08` version 4. On an older connection they are answered `BAD_REQUEST`, or `TOO_LARGE` if a field is over the decode limits, and the connection stays open.

Keys are at most 64 KiB and values at most 4 MiB; larger ones are answered `TOO_LARGE`. Keys compare as Rust strings: byte order of their UTF-8, with no Unicode normalization. Keys starting with a zero byte are reserved for the server's own data (documents live there): GET, PUT and DELETE of one are answered `BAD_REQUEST`, and SCAN skips them. Upgrading: a database written before #127 that holds such keys keeps them on disk, but they can no longer be read through the key-value API. An unknown or reserved kind is answered `BAD_REQUEST`, and the connection stays open.

PUT, DELETE and WRITE_BATCH are acknowledged once the write is durable: in the write-ahead log and fsynced. If the connection drops before the answer arrives, the client cannot know whether the write happened. All three are idempotent, so retrying is safe, though a retry can overwrite a newer value another client wrote in between.

## Responses

| kind | name | body |
|---|---|---|
| `0x81` | WELCOME | `version: u16`, `capabilities: u32` |
| `0x82` | PONG | – |
| `0x83` | VALUE | `value: opt str` (absent: no live value) |
| `0x84` | OK | – |
| `0x86` | ROWS | `count: u32`, then `count` × (`key: str`, `value: str`), then `next: opt str` |
| `0x87` | AUTH_REPLY | `data: str`, a SCRAM message |
| `0x88` | TRAVERSAL | see [Traversals](#traversals) |
| `0xFF` | ERROR | `code: u16`, `message: str` |

## Scanning

SCAN returns live keys in `[start, end)` in key order. An absent `start` or `end` leaves that side unbounded. A response holds at most `min(limit, 1000)` rows. It also stops before a row that would take its rows past 4 MiB, counting each row as key + value + 8 bytes. It always holds at least one row if any remain, however large that row is. `limit` 0 is a bad request.

When there are more rows, ROWS carries `next`, an opaque cursor (today the last key plus a zero byte). Send the same SCAN again with `start = next` for the following page. `next` is present only when another row exists, so the last page never comes back empty.

The server collects a page while holding the engine's read lock, and releases it before writing to the socket. Writers never wait on a slow reader. As a result, **pages are not a snapshot**: a write that lands between two pages may or may not appear in the later one.

## Documents

Version 2 stores JSON documents in named collections. A collection exists once a document is written to it, and stays listed after its documents are deleted.

- **Collection names** are 1 to 64 characters from `A-Z a-z 0-9 _ -`.
- **Ids** are 1 to 512 bytes of UTF-8 without a zero byte. They sort like keys.
- **Documents** are JSON objects ([RFC 8259](https://www.rfc-editor.org/rfc/rfc8259), strictly: no comments, trailing commas, duplicate keys or lone surrogates), nested at most 64 deep with at most 100,000 items in all. The server stores them normalized: no whitespace, the shortest escapes, numbers exactly as written, keys in the order sent. The normalized text must be at most 4 MiB, or the request is answered `TOO_LARGE`.

What each request does:

- **DOC_INSERT** adds a document. If the id exists: `CONFLICT`.
- **DOC_GET** answers the document's JSON, or an absent VALUE.
- **DOC_REPLACE** swaps the whole document. If it doesn't exist: `NOT_FOUND`.
- **DOC_UPSERT** writes it whether or not it exists.
- **DOC_PATCH** applies an [RFC 7396](https://www.rfc-editor.org/rfc/rfc7396) merge patch, which must be an object: `null` removes a field, an object merges, anything else replaces. It answers the patched document. If it doesn't exist: `NOT_FOUND`. A patch whose result would pass the limits above is refused (`TOO_LARGE` or `INVALID_DOCUMENT`) and changes nothing.
- **DOC_DELETE** removes it. If it doesn't exist: `NOT_FOUND`.
- **DOC_SCAN** answers documents as ROWS of (id, JSON), in id order, starting after `after` (absent: from the first). Pages follow the [Scanning](#scanning) rules for size: at most `min(limit, 1000)` documents and 4 MiB, but always at least one. `next`, when present, is the last id of the page: send it as the next `after`.
- **COLLECTIONS** answers ROWS of (name, empty string), in name order after `after`, at most `min(limit, 1000)`. `next`, when present, is the last name: send it as the next `after`.

Each write is atomic and acknowledged once durable, like PUT. Writes to one document are serialized, so two inserts of one id can't both succeed and concurrent patches don't lose each other's changes. A malformed name, id, document or patch is answered `INVALID_DOCUMENT`, with a message giving the byte offset of a JSON error.

Retrying after a dropped connection: replace, upsert and patch give the same result twice. A retried insert may answer `CONFLICT` for its own first attempt, and a retried delete `NOT_FOUND`; read the document to tell. The Rust client never resends an insert.

## Batch writes

WRITE_BATCH writes many keys and documents in one request, all or nothing, with one fsync. The body is `count: u32`, then that many operations, each a tag and its fields:

| tag: `u8` | operation | fields |
|---|---|---|
| 1 | put | `key: str`, `value: str` |
| 2 | delete | `key: str` |
| 3 | upsert a document | `collection: str`, `id: str`, `doc: str` |
| 4 | delete a document | `collection: str`, `id: str` |

- **Order:** operations apply in order, and the last one on a key or document wins. Keys and documents can mix, and collections too.
- **Atomic:** a crash leaves the whole batch or none of it, and so does an error. A SCAN sees all of it or none; separate GETs can straddle it. It isn't a transaction: nothing in it can depend on what is stored.
- **Missing targets:** deleting a key or document that doesn't exist is fine, unlike DOC_DELETE.
- **Limits:** 10,000 operations, the usual limits on each key, value and document, and the usual request frame, about 4 MiB. The batch may take at most 16 MiB in the log with its documents' index entries, so many documents with large indexed arrays can pass it. Over a limit: `TOO_LARGE`.
- **Memory:** index entries can make a batch far bigger than its request. Once the batches being built at the same time reach about 6 MiB, the rest are built one at a time. A batch waiting for its turn doesn't hold the stored document it is about to replace; it reads it again afterwards.
- **Errors:** the code is what the operation alone would get. The message names the first operation at fault, counting from 0: `batch op 17 (people/ada): ...`. Nothing was written, except that after `ENGINE` the outcome is unknown, as for a PUT.
- **Indexes:** a document that a ready index can't take refuses the batch. An index still being built is marked failed instead, as for a single write.

Measured with one client loading 1 KiB documents over loopback on an M-series Mac (`cargo test --release --test bench_batch -- --ignored --nocapture`), and a second client writing one small document at a time meanwhile:

| documents per batch | documents/s | with one index | second client's median write | p99 |
|---|---|---|---|---|
| no batch | 253 | 255 | 8 ms | 9 ms |
| 10 | 2,067 | 2,068 | 8 ms | 16 ms |
| 100 | 10,973 | 10,459 | 11 ms | 20 ms |
| 1,000 | 28,951 | 31,466 | 20 ms | 229 ms |

Batches of about 100 get most of the speed without holding up other writers for long.

An empty batch is answered OK. Kind `0x2A` is kept for batched graph writes.

## Graphs

Version 3 stores graphs of nodes and labelled edges. The storage format is in [graph.md](graph.md).

- **Names:**
  - Graph names and labels are `[A-Za-z0-9_-]`, 1–64 characters.
  - Node ids are 1–512 bytes of UTF-8 without NUL.
  - Properties are a JSON object, with the same limits as a document.
  - Anything else is answered `INVALID_DOCUMENT`. A field over the decode limits (a name, id or cursor over 512 bytes, a label over 64, properties over 4 MiB) is answered `TOO_LARGE` before it gets that far.
- **GRAPH_ADD_NODE** adds a node or replaces its properties. A graph exists once a node is added to it, and stays listed after its nodes are removed.
- **GRAPH_ADD_EDGE** adds an edge or replaces its properties. Both nodes must exist; if one doesn't, the answer is `NOT_FOUND`, naming it.
- **GRAPH_REMOVE_NODE** removes the node and every edge into or out of it, in one atomic write. If the node doesn't exist: `NOT_FOUND`. If its edges don't fit in one write (16 MiB, about 100,000 edges with short ids): `TOO_LARGE`, and nothing changes. Remove some edges first.
- **GRAPH_REMOVE_EDGE** removes an edge. If there is none: `NOT_FOUND`.
- **Retrying removes:** a retried remove may answer `NOT_FOUND` for its own first attempt. Adds give the same result twice.
- **GRAPH_NODE** and **GRAPH_EDGE** answer the properties, or no value.
- **GRAPH_NEIGHBOURS** answers a node's edges in one direction, only those labelled `label` if given.
  - Order: by label, then by the other node's id.
  - Each row is (`<label>`, NUL, `<id>`; properties JSON). Incoming rows have an empty value, because an edge's properties live on its outgoing side; GRAPH_EDGE reads them.
  - `next` is the last row's key. Send it as `after` for the following page.
  - With a label filter, `after` must name that label.
  - A cursor that isn't `<label>` NUL `<id>` is answered `INVALID_DOCUMENT`.
  - A missing node has no edges.
- **GRAPHS** answers graph names, and **GRAPH_NODES** a graph's nodes in id order as (id, properties). Both page like COLLECTIONS and DOC_SCAN.

Pages follow [SCAN's limits](#scanning), counting a neighbour row as its key and value plus 8 bytes: at most 1000 rows and 4 MiB, and always at least one row. Like SCAN, they are not a snapshot.

## Traversals

GRAPH_TRAVERSE (version 3, [#99](https://github.com/Youdahe123/youdaheDB/issues/99)) walks a graph from one start node, hop by hop, and answers one witness path per node it finds. What a walk returns and in what order is in [graph.md](graph.md); this is the encoding.

Request body:

| field | encoding |
|---|---|
| `graph`, `start` | `str` each |
| `hops` | `u8` count, 1 to 16; then per hop `way: u8` (0 out, 1 in, 2 both) and `label: opt str` |
| `mode` | `u8`: 0 k-hop (nodes at the end of exactly that many hops), 1 BFS (every node within that many hops, once) |
| `filter` | `u8` 0, or 1 then `field: str` (top level) and `equals: str`, JSON text of at most 64 KiB; only end nodes whose `field` equals it are kept |
| `max_visits`, `max_results`, `timeout_ms`, `max_result_bytes` | `u32` each |

**Limits.** The server clamps each limit to its own cap, and 0 asks for the cap: 100,000 visits (edge rows read, plus one per filter check), 1,000 results, 3,000 ms, and 4 MiB of path bytes (ids and labels across the paths returned; reaching it stops the walk with reason 2, results). The timeout cap stays well under a client's read timeout, so a retried traversal never runs twice for long. The answer carries the limits actually used.

Response body (TRAVERSAL):

| field | encoding |
|---|---|
| `truncated` | `u8` 0 or 1 |
| `reason` | `u8`: 0 none, 1 visits, 2 results, 3 timeout, 4 size |
| `stopped_at` | `u8` presence, then `u32` the depth that was running (0 is leaving the start); 0 when absent |
| `visits` | `u64` |
| `max_visits`, `max_results`, `timeout_ms`, `max_result_bytes` | `u32` each, the limits used |
| `hops` | `u32` count; per depth `rows: u32`, `bytes: u64`, `new_nodes: u32`, `filtered: u32`, `elapsed_us: u64` |
| `paths` | `u32` count; per path `n: u32` (at least 1), `n` node ids (`str`), then `n - 1` steps of `label: str` and `dir: u8` (0 out, 1 in) |

**Size.** An answer is at most one response frame. The 4 MiB path-bytes cap keeps it close, but the encoding adds 4 bytes per node and per step, so a walk at every cap can pass the frame by a few KiB. If the paths would take it past that, the server keeps them in order up to the frame and leaves the rest out, with `truncated` 1 and `reason` 4 (size). The answer is charged to the memory budget like a SCAN page: a full frame while the walk runs, then twice the body until it's sent. The walk's own working memory (the nodes it has seen, at most one per visit) isn't charged.

Errors: a missing start node is `NOT_FOUND`; a bad graph name, id, label, filter value or limit is `INVALID_DOCUMENT`. A read-only user may traverse.

## Indexes

Version 2 indexes fields of documents ([#128](https://github.com/Youdahe123/youdaheDB/issues/128)), so FIND can answer without reading the whole collection.

- **Paths** name a field by object keys joined with dots, `age` or `address.city`: up to 8 names of 1 to 64 characters from `A-Z a-z 0-9 _ -`.
- **What is indexed:** the value at the path when it is null, a boolean, a number or a string; for an array, each such element (so `tags = "x"` matches `"tags": ["x", "y"]`). Objects, nested arrays and missing fields are not indexed; `= null` does not match a missing field.
- **Order:** null < false < true < numbers (by value: `1`, `1.0` and `1e0` are equal) < strings (by UTF-8 bytes).
- **Limits:** at most 16 indexes per collection, and at most 2,000 index entries per document over all its indexes. A write over that limit on a ready index is answered `INVALID_DOCUMENT`.

Requests:

- **CREATE_INDEX** answers OK once the index exists; documents already stored are added in the background, and writes keep it current meanwhile. `CONFLICT` if it exists.
- **DROP_INDEX** answers OK at once; the entries are deleted in the background. `NOT_FOUND` if there is no such index.
- **INDEXES** answers ROWS of (path, JSON) such as `{"state":"ready"}`, without `next`. States: `building`, `ready`, `failed` (with a `reason`, for example a document over the entry limit; drop it, fix the data, create it again) and `dropping`.
- **FIND** answers ROWS of (id, JSON) for documents whose value at `path` meets the condition, in order of value and then id. It needs a ready index on the path: `NOT_FOUND` without one, `INDEX_BUILDING` while it fills, `INVALID_DOCUMENT` if it failed.
  - `op` 0, equality: `value: str`.
  - `op` 1, range: `lower: opt str`, `lower_inclusive: u8`, `upper: opt str`, `upper_inclusive: u8`. At least one bound. A one-sided range stays within its bound's type (`> 5` matches numbers only); two bounds must be the same type.
  - Values are JSON text of a scalar.
  - Pages follow the [Scanning](#scanning) rules for size. A document matching through several array elements is returned once. `next`, when present, is an opaque cursor: send it as the next `after`. A page may hold fewer rows than asked for and still carry `next`.
  - Each document is checked against the condition as it is read, so a write racing the FIND never returns a document that doesn't match. As with SCAN, pages are not a snapshot: a document written while a FIND pages may be returned or missed, never twice.

Every write keeps index entries in the same atomic batch as its document, so after a crash an index never disagrees with its documents. A backfill interrupted by a crash or a restart resumes where it stopped.

## Errors

| code | name | server closes? | meaning |
|---|---|---|---|
| 1 | BAD_FRAME | yes | frame length shorter than its header |
| 2 | BAD_REQUEST | no, except during the handshake | malformed body, unknown kind, flags set |
| 3 | TOO_LARGE | for frames, yes | key, value or frame over the limits |
| 4 | UNSUPPORTED_VERSION | yes | no version in common |
| 5 | HANDSHAKE_REQUIRED | yes | a request before Hello |
| 6 | AUTH_FAILED | yes | authentication failed or mechanism not offered |
| 7 | ENGINE | no | the engine returned an error; `message` has it |
| 8 | BUSY | on connect, or a request body over the memory budget | too many connections, or out of memory budget |
| 9 | SHUTTING_DOWN | yes | the server is stopping; sent to connections waiting between requests |
| 10 | CONFLICT | no | version 2: DOC_INSERT of an id that exists |
| 11 | NOT_FOUND | no | version 2: DOC_REPLACE, DOC_PATCH or DOC_DELETE of a document that doesn't exist; DROP_INDEX or FIND with no such index. Version 3: removing a node or edge that doesn't exist, or an edge to a missing node |
| 12 | INVALID_DOCUMENT | no | version 2: a bad collection name, id, document, patch, index path or find condition. Version 3: a bad graph name, node id, label, properties or neighbours cursor |
| 13 | INDEX_BUILDING | no | version 2: FIND on an index still being built; retry later |
| 14 | READ_ONLY | no | the logged-in user is read-only and the request writes: PUT, DELETE, WRITE_BATCH, DOC_INSERT, DOC_REPLACE, DOC_UPSERT, DOC_PATCH, DOC_DELETE, CREATE_INDEX, DROP_INDEX, GRAPH_ADD_NODE, GRAPH_REMOVE_NODE, GRAPH_ADD_EDGE, GRAPH_REMOVE_EDGE, and SQL unless the statement starts with the SELECT keyword and parses as a SELECT. Nothing ran |

A client must treat a code it doesn't know as a generic failure: new codes can arrive without a new version.

## Limits and timeouts

These are the defaults. Embedders set them in `ServerConfig`.

| | default |
|---|---|
| connections | 256; one more is answered BUSY and closed |
| memory for requests and responses, all connections together | 512 MiB; a request over it is answered BUSY |
| handshake: connect to a complete Hello | 5 s |
| idle between requests | 300 s |
| rest of a frame once its first byte arrived | 10 s |
| writing a whole response | 10 s |

The memory budget charges a request body twice (its bytes and the strings decoded from them) from the moment its header arrives until its answer is sent, and a GET value or SCAN page twice (the response and its encoded frame) until it is sent. A SCAN reserves about 8.3 MiB while it collects its page, then keeps twice the page's size. A body that doesn't fit is answered BUSY and the connection closed, since its bytes were never read; a GET or SCAN that doesn't fit is answered BUSY and the connection stays open.

Every deadline is absolute. A client that trickles one byte at a time is closed when the deadline passes, however steadily the bytes arrive.

## Stopping

When the server stops, it shuts the reading side of every connection. A connection waiting between requests is answered SHUTTING_DOWN and closed. One in the middle of a request finishes it and gets 1 s to send the answer, after which every connection is closed outright. The standalone binary has no clean stop yet: killing it is safe, because every acknowledged write is already in the fsynced log, and the next start replays it.

## Security

Neither version has **encryption**.
- **Without a users file** there is no authentication either: anyone who can reach the port can read and write everything.
- **With a users file**, every connection logs in with SCRAM-SHA-256.
  - The password never crosses the wire, and the login proves both sides know it.
  - It does not protect the session afterwards: someone on the network path can read the traffic or take over the connection after login.
  - The client's check of `v=` stops a fake server. It does not stop a man in the middle.

So by default the server only listens on a loopback address and refuses to start on any other. `--allow-plaintext-remote` overrides that.

To reach it from another machine, put it behind an encrypted tunnel ([stunnel](https://www.stunnel.org/), [spiped](https://www.tarsnap.com/spiped.html), WireGuard or SSH) and keep it bound to loopback. Use a users file as well.

## SQL extension

Protocol v3 kind `0x30` carries a statement string (64 KiB maximum) followed
by a JSON array string for positional parameters. Success is a present VALUE
containing the [SQL result](sql.md) as JSON. Invalid syntax and execution
errors return BAD_REQUEST. Earlier v3 servers reject the new kind. A client
must not replay a statement after losing its response.

Closing the connection cancels a running SELECT: the server looks for the
close before each page of the scan and stops without answering. Shutting only
the writing side counts as closing, so keep it open until the reply arrives.
The close isn't seen while the client has sent another request behind the
SELECT, or while one page crosses many deleted rows that compaction hasn't
removed yet. A client that vanishes without closing (its power or network
went) isn't noticed. Statements that write always finish. Servers up to 0.1.9
finish the SELECT too.
