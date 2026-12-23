# M1 · Storage engine: learn before building

**Purpose:** prepare to reason about the single-node LSM engine in [milestone #1](https://github.com/Youdahe123/youdaheDB/milestone/1). Read this before changing WAL, memtable, SSTable, scan, compaction, or durability code. The roadmap's order matters: get the engine running, prove crash behavior, then tune.

## Study path

1. **LSM design and the on-disk shape.** Read the original [LSM-tree paper](https://doi.org/10.1007/s002360050048) by Patrick O'Neil et al., then Google's [LevelDB implementation notes](https://github.com/google/leveldb/blob/main/doc/impl.md). Track how a WAL and memtable become sorted tables, how tombstones hide old values, and how reads reconcile data from multiple runs.
2. **Merge, compaction, and filters.** Use the [RocksDB compaction guide](https://github.com/facebook/rocksdb/wiki/Compaction) and [Bloom filter guide](https://github.com/facebook/rocksdb/wiki/RocksDB-Bloom-Filter) as implementation-oriented comparisons. A Bloom filter may say “possibly present” or “definitely absent,” never “definitely present”; it must not change correctness.
3. **Crash safety.** Read Pillai et al., [*All File Systems Are Not Created Equal*](https://www.usenix.org/conference/osdi14/technical-sessions/presentation/pillai), and compare its crash-consistency findings with the engine's file writes. Understand the difference between writing file contents, syncing the file, atomically renaming it, and syncing the containing directory.
4. **Watch a database course alongside the papers.** The [CMU 15-445/645 Fall 2024 lecture playlist](https://www.youtube.com/playlist?list=PLSE8ODhjZXjYDBpQnSymaectKjxCy6BYq) provides visual grounding in database storage, indexing, and execution. Use it to build intuition, then rely on the engine papers and code for exact LSM behavior.
5. **Measure the actual workload.** Review the repository's [benchmark and contention notes](../contention.md) and the milestone's benchmark issue. Define read/write mix, value sizes, warm-up, durability mode, repetitions, and tail latency before trusting a throughput number.

## Before implementation, be able to explain

- After a crash at each write/flush/install step, which acknowledged writes may be lost, and how recovery decides what is committed?
- When the same key exists in the memtable and several SSTables, which value wins? When is a tombstone safe to discard?
- Why does a range scan need a merge iterator, and why can compaction reuse that reasoning?
- What false-positive rate and memory/CPU trade-off does a Bloom filter buy? Why can it never produce a false negative?
- Which claim is being tested by each crash-injection point and benchmark?

## Traps to keep visible

Do not treat a successful `write` as durable without the required sync contract. Do not publish performance numbers before crash recovery and atomic SSTable installation are tested. Do not optimize compaction by duplicating merge logic that range scans already need. Bloom filters, sparse indexes, and leveled compaction are performance choices; WAL replay, tombstones, and manifest/install ordering are correctness choices.

**Project reading:** [roadmap and dependency order](https://github.com/Youdahe123/youdaheDB/issues/51), [current hash-ring/engine documentation index](https://github.com/Youdahe123/youdaheDB/tree/main/docs).
