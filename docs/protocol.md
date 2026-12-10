# youdaheDB wire protocol, version 1

The server (`youdahedb-server`, [#19](https://github.com/Youdahe123/youdaheDB/issues/19)) speaks a binary request/response protocol over TCP. [`src/wire.rs`](../src/wire.rs) implements it for the server and for clients.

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
2. The server answers **Welcome** (`version: u16`, `capabilities: u32`), with the highest version both sides speak. With no version in common it answers `UNSUPPORTED_VERSION` and closes.
3. Any request before a Welcome is answered `HANDSHAKE_REQUIRED`, and the server closes. Every error during the handshake closes the connection, `BAD_REQUEST` included (a bad magic, a truncated Hello, flags set).

Version 1 servers offer one mechanism, `NONE`. Asking for any other is answered `AUTH_FAILED`, and the server closes. Authentication (SCRAM-SHA-256) will arrive as a new mechanism and the reserved `AUTH` kind, with no change to framing.

The whole Hello must arrive within 5 s of connecting.

## Requests

| kind | name | body | success response |
|---|---|---|---|
| `0x01` | HELLO | see above | WELCOME |
| `0x02` | PING | – | PONG |
| `0x03` | GET | `key: str` | VALUE |
| `0x04` | PUT | `key: str`, `value: str` | OK |
| `0x05` | DELETE | `key: str` | OK |
| `0x06` | SCAN | `start: opt str`, `end: opt str`, `limit: u32` | ROWS |
| `0x07` | AUTH | reserved | – |
| `0x7F` | STARTTLS | reserved | – |

Keys are at most 64 KiB and values at most 4 MiB; larger ones are answered `TOO_LARGE`. Keys compare as Rust strings: byte order of their UTF-8, with no Unicode normalization. An unknown or reserved kind is answered `BAD_REQUEST`, and the connection stays open.

PUT and DELETE are acknowledged once the write is durable: in the write-ahead log and fsynced. If the connection drops before the answer arrives, the client cannot know whether the write happened. Both are idempotent, so retrying is safe.

## Responses

| kind | name | body |
|---|---|---|
| `0x81` | WELCOME | `version: u16`, `capabilities: u32` |
| `0x82` | PONG | – |
| `0x83` | VALUE | `value: opt str` (absent: no live value) |
| `0x84` | OK | – |
| `0x86` | ROWS | `count: u32`, then `count` × (`key: str`, `value: str`), then `next: opt str` |
| `0xFF` | ERROR | `code: u16`, `message: str` |

## Scanning

SCAN returns live keys in `[start, end)` in key order. An absent `start` or `end` leaves that side unbounded. A response holds at most `min(limit, 1000)` rows. It also stops before a row that would take its rows past 4 MiB, counting each row as key + value + 8 bytes. It always holds at least one row if any remain, however large that row is. `limit` 0 is a bad request.

When there are more rows, ROWS carries `next`, an opaque cursor (today the last key plus a zero byte). Send the same SCAN again with `start = next` for the following page. `next` is present only when another row exists, so the last page never comes back empty.

The server collects a page while holding the engine's read lock, and releases it before writing to the socket. Writers never wait on a slow reader. As a result, **pages are not a snapshot**: a write that lands between two pages may or may not appear in the later one.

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

Version 1 has **no authentication and no encryption**. Anyone who can reach the port can read and write everything. So by default the server only listens on a loopback address and refuses to start on any other. `--allow-plaintext-remote` overrides that.

To reach it from another machine, put it behind an encrypted tunnel ([stunnel](https://www.stunnel.org/), [spiped](https://www.tarsnap.com/spiped.html), WireGuard or SSH) and keep it bound to loopback.
