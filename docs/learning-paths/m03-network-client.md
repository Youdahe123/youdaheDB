# M3 · Network and client: learn before building

**Purpose:** prepare for [M3 · Network & client](https://github.com/Youdahe123/youdaheDB/milestone/3): a versioned TCP protocol, configuration, SCRAM authentication, Rust client library, and CLI. A database protocol is a long-lived compatibility and security boundary.

## Study path

1. **TCP is a byte stream, not a message protocol.** Read [RFC 9293](https://www.rfc-editor.org/rfc/rfc9293.html) and the repository's [wire protocol description](../protocol.md). Decide how framing, lengths, request IDs, versions, malformed frames, timeouts, and connection closure work. A single read is not guaranteed to return a whole request.
2. **Authentication, precisely.** Read [RFC 5802 (SCRAM)](https://www.rfc-editor.org/rfc/rfc5802.html) and [RFC 7677 (SCRAM-SHA-256)](https://www.rfc-editor.org/rfc/rfc7677.html), then PostgreSQL's [SCRAM authentication notes](https://www.postgresql.org/docs/current/sasl-authentication.html). Follow nonce construction, salt/iteration handling, proof verification, stored verifier formats, and constant-time comparisons. SCRAM proves possession; it does not encrypt the connection.
3. **A client is a protocol implementation too.** Review Rust's [`TcpStream`](https://doc.rust-lang.org/std/net/struct.TcpStream.html) and `Read`/`Write` contracts. Design typed request/response APIs, explicit errors, reconnect behavior, and compatibility tests against the server.
4. **Configuration is part of the security model.** Review [the project's configuration guide](../config.md): defaults, listen address, data directory, secret handling, and whether remote plaintext is allowed must be explicit and safe.

## Before implementation, be able to explain

- Can the decoder handle a frame split across reads, multiple frames in one read, oversized lengths, and a peer that stops mid-frame?
- How does an incompatible client version fail without misinterpreting later bytes?
- What exactly does the server store for a password, and what does TLS add that SCRAM alone does not?
- What is retried after a timeout? Could the server have applied a write even though the client never saw its response?

## Traps to keep visible

Never assume TCP packet boundaries equal protocol messages. Cap allocations before trusting peer-supplied lengths. Don't expose secrets in command-line arguments, logs, or error text. Don't retry non-idempotent operations blindly after an ambiguous disconnect. Keep authentication before client-library work so the client exercises the real handshake.

**Project reading:** [M3 roadmap](https://github.com/Youdahe123/youdaheDB/issues/53), [protocol](../protocol.md), [configuration](../config.md).
