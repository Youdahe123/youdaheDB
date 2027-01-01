# Traces

A trace says what one operation did and where its time went. Today that covers `get` in the Rust library, and ships after 0.1.9. Writes and scans come next ([#104](https://github.com/Youdahe123/youdaheDB/issues/104)). The server, the clients and the app can't return one yet ([#106](https://github.com/Youdahe123/youdaheDB/issues/106)).

```rust
let (value, trace) = db.get_traced("user:1");
println!("{trace}");             // for people
println!("{}", trace.to_json()); // for programs
```

You get the trace even when the read fails. A plain `get` never reads the clock or records anything: the traced and untraced paths are compiled separately.

## Steps

The steps come in the order they happened. Each has `at`, when it began counting from the start of the call, and `took`.

| Step | Meaning |
|---|---|
| `read_lock` | Waited for the engine's read lock |
| `memtable` | Looked in memory: the active memtable, or the `frozen` one being flushed |
| `level_skip` | No table in this level covers the key (level 1 and below) |
| `bloom_skip` | The table's Bloom filter ruled the key out, so its file wasn't read |
| `range_skip` | The key sorts before the table's first key, so its file wasn't read |
| `block_read` | Opened the table, read one block and searched it. Its time includes the Bloom filter and index checks before that |

`memtable` and `block_read` carry an `outcome`: `found`, `deleted` (a tombstone, which ends the search), `not_found` or `error`. A `block_read` that ends in `not_found` is usually a Bloom filter false positive.

## Reading one correctly

- `block_read` counts what was asked of the operating system. It may have had the bytes in memory, so it isn't a count of disk reads.
- `total` is measured, not added up. The text form shows the time between steps on its last line; in JSON it is `total_ns - totals.in_steps_ns`.
- A step can be shorter than the clock's tick (41 ns on Apple silicon) and show as zero.
- At most 256 steps are listed, and `dropped` counts the rest. `totals` covers all of them.

## Who should see one

A trace never contains a key, a value or an error message. It does show how the storage is laid out, and that a missing key was deleted rather than never written. Keep it for whoever runs the database.

## JSON

One object on one line, with durations in whole nanoseconds. `v` is 1. Later versions may add steps and fields without changing `v`, so ignore any you don't know.

```json
{"v":1,"op":"get","total_ns":90500,"events":[{"at_ns":100,"took_ns":50,"step":"read_lock"}],"dropped":0,"totals":{"in_steps_ns":50,"lock_wait_ns":50,"level_skips":0,"bloom_skips":0,"range_skips":0,"block_reads":0,"block_bytes":0}}
```
