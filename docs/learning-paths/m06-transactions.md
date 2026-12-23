# M6 · Transactions: learn before building

**Purpose:** prepare for [M6 · Transactions](https://github.com/Youdahe123/youdaheDB/milestone/6): atomic batches, multi-version reads, clocks, distributed commit, conflict detection, and consistency guarantees. The sequence matters because MVCC changes storage and read semantics beneath later features.

## Study path

1. **MVCC and isolation.** Read PostgreSQL's [MVCC introduction](https://www.postgresql.org/docs/current/mvcc-intro.html) and [transaction isolation guide](https://www.postgresql.org/docs/current/transaction-iso.html). Work through a two-session schedule and identify which versions each snapshot may see. A timestamped key encoding also changes compaction and tombstone-retention rules.
2. **Clock semantics.** Read Kulkarni et al., [*Logical Physical Clocks and Consistent Snapshots in Globally Distributed Databases*](https://cse.buffalo.edu/tech-reports/2014-04.pdf). A hybrid logical clock combines physical time with a logical counter; it does not make unsynchronized wall clocks equal or establish causality without message propagation.
3. **Atomic commit and conflicts.** Read Gray and Lamport, [*Consensus on Transaction Commit*](https://arxiv.org/abs/cs/0408036), to understand classic 2PC's blocking coordinator failure. Then read Kung and Robinson, [*On Optimistic Methods for Concurrency Control*](https://doi.org/10.1145/319566.319567), for validation-based conflict detection.
4. **State guarantees precisely.** Compare linearizability with serializability and causal consistency using [Jepsen's consistency models](https://jepsen.io/consistency). The API must say whether a guarantee applies per key, per shard, or across a transaction.
5. **Watch the database course material.** The [CMU 15-445/645 Fall 2024 lectures](https://www.youtube.com/playlist?list=PLSE8ODhjZXjYDBpQnSymaectKjxCy6BYq) complement the papers with visual explanations of transaction processing and concurrency control.

## Before implementation, be able to explain

- Which versions are visible to a snapshot, and when can old versions be safely garbage-collected?
- How are snapshot timestamps assigned consistently across participants?
- What durable state lets a participant/coordinator recover an in-doubt 2PC transaction?
- What does OCC validate, and what does the client see after a conflict?
- What does each read consistency level guarantee during a partition?

## Traps to keep visible

Do not begin the invasive MVCC key-format change without the M1 crash harness and benchmark baseline; [the roadmap explicitly gates it](https://github.com/Youdahe123/youdaheDB/issues/56). A wall-clock timestamp alone is not a transaction protocol. Classic 2PC can block, and a vague “strong” label is not a consistency specification.

**Project reading:** [M6 build sequence](https://github.com/Youdahe123/youdaheDB/issues/56).
