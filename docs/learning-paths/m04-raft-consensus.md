# M4 · Raft consensus: learn before building

**Purpose:** prepare for [M4 · Raft consensus](https://github.com/Youdahe123/youdaheDB/milestone/4). Raft turns failures and message reordering into ordinary cases; its safety rules must survive restart, partitions, and partial log overlap.

## Study path

1. **Read the protocol before code.** Read Ongaro and Ousterhout, [*In Search of an Understandable Consensus Algorithm*](https://raft.github.io/raft.pdf), alongside the [Raft site and interactive visualization](https://raft.github.io/). Make a state/transition table for terms, votes, log matching, commit index, and apply index.
2. **Persistence and commit safety.** Pay particular attention to persistent `currentTerm`, `votedFor`, and log entries; the log-matching property; and the restriction on advancing commit index using entries from the leader's current term. A reply sent before durable state is persisted can violate the protocol after a crash.
3. **Snapshots and membership.** Read the paper sections on log compaction and joint consensus. A snapshot must preserve the last included index/term and state-machine state. Membership changes are a protocol, not a configuration-file edit.
4. **Test histories under faults.** Read Herlihy and Wing's [linearizability paper](https://cs.brown.edu/~mph/HerlihyW90/p463-herlihy.pdf) and Jepsen's [linearizability explainer](https://jepsen.io/consistency/models/linearizable). Study [FoundationDB simulation/testing](https://apple.github.io/foundationdb/testing.html) for deterministic control of crash, delay, partition, and clock behavior.

## Before implementation, be able to explain

- Which state must be persisted before responding to a vote or append request?
- Why do matching index and term imply matching log prefixes? What repairs a divergent follower?
- Why is “replicated on a majority” not by itself the commit rule for every old-term entry?
- How do you distinguish safety (never return a wrong answer) from liveness (eventually make progress)?
- What history should a linearizability checker reject, and how will a known-buggy mode prove that the checker detects it?

## Traps to keep visible

Happy-path leader election is not evidence of consensus correctness. Network partitions, reordered replies, restart between persistence and response, and partial snapshot installation expose the hard bugs. Simulate these deterministically, then check client-observed histories; do not test Raft only by inspecting internal state.

**Project reading:** [M4's required order and safety gates](https://github.com/Youdahe123/youdaheDB/issues/54), [MIT distributed systems course](https://pdos.csail.mit.edu/6.824/).
