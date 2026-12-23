# M12 · v0.1 usable: learn before building

**Purpose:** prepare for [M12 · v0.1 Usable](https://github.com/Youdahe123/youdaheDB/milestone/12): a local, single-node database a user can actually operate from the desktop app, with documents, indexes, and graph traversals. This is a product slice, not a requirement to finish every roadmap feature.

## Study path

1. **Document semantics.** Read [RFC 8259 (JSON)](https://www.rfc-editor.org/rfc/rfc8259.html) and [RFC 7396 (JSON Merge Patch)](https://www.rfc-editor.org/rfc/rfc7396.html), then compare the project's [SQL and document API behavior](../sql.md). Specify insert/upsert/replace/patch/delete semantics, null handling, ID rules, limits, and whether retries are idempotent.
2. **Indexes must agree with documents.** Read PostgreSQL's [JSON types and indexing guide](https://www.postgresql.org/docs/current/datatype-json.html) for a practical comparison of index choices and operator trade-offs. Define index creation/backfill, concurrent writes during backfill, stale-entry cleanup, crash recovery, and what a query does while an index is building.
3. **Client and release contracts.** Read the project SDKs' [conformance tests](../../sdk/conformance.json), [Python SDK guide](../../sdk/python/README.md), and [TypeScript SDK guide](../../sdk/node/README.md). Study Rust's [Cargo publishing guide](https://doc.rust-lang.org/cargo/reference/publishing.html) and the official [Python packaging tutorial](https://packaging.python.org/en/latest/tutorials/packaging-projects/). Treat SDK conformance, versioning, and platform release smoke tests as part of usability.
4. **Keep scope tied to launch.** Read [the v0.1 launch issue](https://github.com/Youdahe123/youdaheDB/issues/160) and [M12 roadmap](https://github.com/Youdahe123/youdaheDB/issues/139). Hosted Cloud, MCP, Docker, and extra clients are explicitly not all launch blockers.

## Before implementation, be able to explain

- What does each CRUD operation do when the ID exists, is missing, or a retry follows a lost response?
- How does an index stay correct across writes, deletes, restarts, and a partially completed backfill?
- What paginated behavior and limits let the desktop browser handle a large collection?
- Which SDK tests define the cross-language API contract?
- Can a clean install create a project, add/query data, and recover after restart without an account?

## Traps to keep visible

Do not treat JSON object order as meaningful or confuse SQL `NULL` with patch deletion semantics. An index is part of correctness, not merely an accelerator. A release is not usable until a clean machine can install, start, persist, upgrade, and recover it.

**Product boundary:** [M12 engine scope](https://github.com/Youdahe123/youdaheDB/issues/139), [M13 app scope](https://github.com/Youdahe123/youdaheDB/issues/140), and [v0.1 launch gate](https://github.com/Youdahe123/youdaheDB/issues/160).
