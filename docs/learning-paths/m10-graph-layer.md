# M10 · Graph layer: learn before building

**Purpose:** prepare for [M10 · Graph layer](https://github.com/Youdahe123/youdaheDB/milestone/10): graph key encoding on the LSM engine, atomic node/edge writes, traversal, bounded pattern matching, and eventually cross-shard execution.

## Study path

1. **Graph model and storage.** Read the project's [graph design](../graph.md). Be explicit about node identity, directed edges, labels, properties, reverse lookups, adjacency-key ordering, and how node deletion affects incident edges. The LSM engine gives durable ordered keys, not graph semantics for free.
2. **Traversal semantics and bounds.** Review the [Neo4j Cypher `MATCH` reference](https://neo4j.com/docs/cypher-manual/current/clauses/match/) and Apache TinkerPop's [graph traversal documentation](https://tinkerpop.apache.org/docs/current/reference/). Contrast fixed-hop traversal with BFS/shortest-path behavior; define duplicate handling, direction, path results, and termination.
3. **Correctness and performance.** Read the M10 [build order](https://github.com/Youdahe123/youdaheDB/issues/103): implement the API, then executor, then benchmark/crash-test before the pattern language. Measure visited vertices, edges scanned, fan-out, memory, and result size on skewed as well as uniform graphs.
4. **Distribution is a separate problem.** Treat cross-shard traversals as a later extension: they require routing, network fan-out, partial failures, budgets, and result merging. Compare the single-node baseline first.

## Before implementation, be able to explain

- Which key ranges represent a node's outgoing and incoming edges, and which scans support neighbor lookup?
- Are node/edge changes atomic as a batch? What remains after a crash between related writes?
- Does BFS return one shortest path per node, every path, or a bounded subset? What is the ordering?
- What limits cap hops, visited nodes, time, output bytes, and high-degree fan-out?
- How are labels/properties encoded without making scans ambiguous or unsafe?

## Traps to keep visible

Graph traversals can grow exponentially with branching factor. Make limits server-enforced and test high-degree/cyclic graphs. Atomic node/edge writes need a defined invariant and crash test. A small Cypher subset must reject unsupported syntax instead of silently changing its meaning.

**Project reading:** [M10 roadmap](https://github.com/Youdahe123/youdaheDB/issues/103), [graph design](../graph.md), [M12's local-first v0.1 scope](https://github.com/Youdahe123/youdaheDB/issues/139).
