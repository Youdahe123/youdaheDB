# M5 · Sharding: learn before building

**Purpose:** prepare for [M5 · Sharding](https://github.com/Youdahe123/youdaheDB/milestone/5): stable partition placement, dynamic membership, routing, data movement, and placement constraints. Sharding spreads capacity; the roadmap treats each shard's Raft group as the durability mechanism.

## Study path

1. **Partitioning and movement.** Read Karger et al., [*Consistent Hashing and Random Trees*](https://doi.org/10.1145/258533.258660), then the [Dynamo paper](https://www.allthingsdistributed.com/files/amazon-dynamo-sosp2007.pdf). Compare key ranges with a hash ring and understand why virtual nodes improve statistical balance without promising equal load.
2. **Stable placement contract.** Read the project's detailed [hash-ring design](../hash-ring.md). Hash algorithm, input encoding, stable node IDs, membership view, and virtual-node count must match across processes. A process-randomized hasher makes ownership change after restart.
3. **Membership and routing are separate.** Review Cassandra's [Dynamo architecture notes](https://cassandra.apache.org/doc/latest/cassandra/architecture/dynamo.html). Membership/failure detection tells the router who is present; routing calculates ownership; neither operation copies data.
4. **Rebalancing and geography.** Read the milestone issues for split/merge, retryable migration, and region-aware replica placement. For each move, specify source/destination ownership epochs, copy progress, write forwarding, cutover, and recovery after coordinator failure.

## Before implementation, be able to explain

- How much key movement should joining or removing one node cause, and how will distribution be measured?
- What happens when nodes disagree about membership or hash version?
- How does a client distinguish “wrong owner,” “temporarily unavailable,” and “migration in progress”?
- How are writes made safe while a range is copied and ownership changes?
- Which placement rules constrain a replica set across failure domains or regions?

## Traps to keep visible

Consistent hashing limits remapping; it does not provide failure detection, replication, load balance by bytes or request rate, or migration. Never cut over before copied data and concurrent writes are reconciled. Use explicit membership/placement epochs and test stale routers and interrupted moves.

**Project reading:** [M5 build order](https://github.com/Youdahe123/youdaheDB/issues/55), [hash-ring contract](../hash-ring.md), [Dynamo-inspired design](https://cassandra.apache.org/doc/latest/cassandra/architecture/dynamo.html).
