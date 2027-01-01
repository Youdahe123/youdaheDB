# Traces

A trace says what one operation did and where its time went. Today that covers `get`, `put`, `delete` and write batches in the Rust library. Scans come next ([#104](https://github.com/Youdahe123/youdaheDB/issues/104)). The server, the clients and the app can't return one yet ([#106](https://github.com/Youdahe123/youdaheDB/issues/106)).

```rust
let (value, trace) = db.get_traced("user:1");
println!("{trace}");             // for people
println!("{}", trace.to_json()); // for programs

let (result, trace) = db.put_traced("user:1", "ada");
let (result, trace) = db.delete_traced("user:1");
let (result, trace) = db.write_traced(batch); // a WriteBatch
```

You get the trace even when the call fails. A plain `get` never reads the clock or records anything: the traced and untraced paths are compiled separately. So is the commit of a group of writes that nobody traces. If one write in a group is traced, whoever leads the group times it, even when the leader's own call isn't traced.

## Steps

The steps come in the order they began. Each has `at`, when it began counting from the start of the call, and `took`.

| Step | Meaning |
|---|---|
| `read_lock` | Waited for the engine's read lock |
| `memtable` | Looked in memory: the active memtable, or the `frozen` one being flushed |
| `level_skip` | No table in this level covers the key (level 1 and below) |
| `bloom_skip` | The table's Bloom filter ruled the key out, so its file wasn't read |
| `range_skip` | The key sorts before the table's first key, so its file wasn't read |
| `block_read` | Opened the table, read one block and searched it. Its time includes the Bloom filter and index checks before that |

`memtable` and `block_read` carry an `outcome`: `found`, `deleted` (a tombstone, which ends the search), `not_found` or `error`. A `block_read` that ends in `not_found` is usually a Bloom filter false positive.

A write has these steps:

| Step | Meaning |
|---|---|
| `queue_wait` | Waited for its group commit. `group_writes` counts the calls in the group, and a batch is one call |
| `write_lock` | Waited for the engine's write lock |
| `room_wait` | The memtable was full, so it waited for the background flush. The write lock is then taken again |
| `wal_rotate` | The log file was full, so a new one was started. Its time includes that file's own fsyncs |
| `wal_write` | Handed the group's log record to the operating system. `bytes` is the whole record, with every write in the group |
| `wal_sync` | The fsync that makes the group durable |

The last three carry `ok`, which is `false` when the step failed. Adding the writes to the memtable isn't a step: it is part of the time between steps.

## Leaders and followers

Writes that arrive together are saved as one group with one fsync. One of the calls, the leader, does that for all of them ([group commit](architecture.md)). `queue_wait` says which one this was:

- `led: true`: this call led its group. The queue wait ends when the group starts, and the other steps follow it.
- `led: false`: another call led. The queue wait lasts until the result came back, and the other steps happened **during** it. The text form indents them.

```
put took 6054.38 µs
       0.29 µs    6052.88 µs  queue: group of 4, led by another call
    3037.33 µs       0.08 µs    write lock
    3038.38 µs       6.83 µs    log: wrote 95 bytes
    3045.25 µs    2994.75 µs    log: fsync
                     1.50 µs  between steps
```

So don't add up a follower's steps. `totals` already leaves them out: a follower's `wal_sync_ns` is 0 and its time is all in `queue_wait_ns`. To see how long the fsync took, read the `wal_sync` step.

If the leader panics, its followers get an error and a trace of the steps that had ended. The step it panicked in isn't listed.

## Reading one correctly

- `block_read` counts what was asked of the operating system. It may have had the bytes in memory, so it isn't a count of disk reads.
- `total` is measured, not added up. The text form shows the time between steps on its last line; in JSON it is `total_ns - totals.in_steps_ns`.
- A step can be shorter than the clock's tick (41 ns on Apple silicon) and show as zero.
- At most 256 steps are listed, and `dropped` counts the rest. `totals` covers all of them, except what happened during a follower's queue wait.

## Who should see one

A trace never contains a key, a value or an error message. It does show how the storage is laid out, and that a missing key was deleted rather than never written. Keep it for whoever runs the database.

## JSON

One object on one line, with durations in whole nanoseconds. `v` is 1. Later versions may add steps and fields without changing `v`, so ignore any you don't know.

```json
{"v":1,"op":"get","total_ns":90500,"events":[{"at_ns":100,"took_ns":50,"step":"read_lock"}],"dropped":0,"totals":{"in_steps_ns":50,"lock_wait_ns":50,"level_skips":0,"bloom_skips":0,"range_skips":0,"block_reads":0,"block_bytes":0,"queue_wait_ns":0,"room_wait_ns":0,"wal_rotate_ns":0,"wal_write_ns":0,"wal_sync_ns":0}}
```
