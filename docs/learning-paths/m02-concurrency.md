# M2 · Concurrency: learn before building

**Purpose:** prepare for [M2 · Concurrency](https://github.com/Youdahe123/youdaheDB/milestone/2): thread-safe access, batching, background flush/compaction, and deterministic OS abstractions. The key question is not “how do we add threads?” but “what invariants stay true while readers, writers, and maintenance work overlap?”

## Study path

1. **Ownership and synchronization in Rust.** Read [The Rust Book, Fearless Concurrency](https://doc.rust-lang.org/book/ch16-00-concurrency.html), then the standard library docs for [`Mutex`](https://doc.rust-lang.org/std/sync/struct.Mutex.html), [`RwLock`](https://doc.rust-lang.org/std/sync/struct.RwLock.html), and [`Condvar`](https://doc.rust-lang.org/std/sync/struct.Condvar.html). First identify shared state and lock order; start with the roadmap's coarse lock and measure before splitting it.
2. **Amortizing durable writes.** Read PostgreSQL's [WAL configuration documentation](https://www.postgresql.org/docs/current/runtime-config-wal.html), especially `commit_delay` and group commit. Separate concurrent-writer group commit from an explicit batch API: they amortize sync work under different workloads.
3. **Testing concurrency and failures.** Study FoundationDB's [simulation and testing approach](https://apple.github.io/foundationdb/testing.html). Its central lesson is to make time, randomness, and I/O controllable so tests can reproduce schedules and injected failures instead of hoping a race occurs.
4. **Define shutdown and backpressure.** Trace who owns background workers, how they are stopped and joined, and what happens when flush/compaction falls behind. A bounded queue and explicit shutdown contract are part of correctness, not polish.

## Before implementation, be able to explain

- Which state is protected by each lock, what is the lock order, and can an I/O wait hold a lock needed by foreground reads?
- When may a writer be acknowledged relative to WAL append and `sync_all`? What does a failed sync do to every member of a commit group?
- What exact workload benefits from group commit, and what workload still needs an explicit batch API?
- How can a test deterministically advance a clock, fail a filesystem operation, or reproduce a particular interleaving?

## Traps to keep visible

More locks are not automatically more concurrency; they can create lock-order deadlocks and inconsistent snapshots. A batch must be all-or-nothing according to its contract, including recovery. Background tasks need bounded work, observable errors, clean shutdown, and retry rules. Test the error paths and shutdown races, not only the happy path.

**Project reading:** [M2 build order and rationale](https://github.com/Youdahe123/youdaheDB/issues/52), [M1 benchmark notes](../contention.md).
