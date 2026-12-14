# Graph key format (#97)

Nodes and edges are ordinary engine keys in the reserved range (keys that
start with a NUL byte, which the public key-value API refuses). A node's
adjacency list is one prefix scan.

| What | Key | Value |
|---|---|---|
| graph | `\0g\0<graph>` | `{}`, written with the graph's first node |
| node | `\0gn\0<graph>\0<id>` | properties, a JSON object |
| outgoing edge | `\0ge\0<graph>\0<src>\0<label>\0<dst>` | properties, a JSON object |
| incoming edge | `\0gr\0<graph>\0<dst>\0<label>\0<src>` | empty |

- Graph names and labels: `[A-Za-z0-9_-]`, 1–64 characters.
- Node ids: 1–512 bytes of UTF-8, without NUL.

No component can contain NUL, so NUL separates them without escaping. NUL
also sorts below every other character, so `\0ge\0<graph>\0<src>\0` holds
exactly `src`'s outgoing edges, sorted by label and then by destination.
Node `a`'s prefix ends `a\0`, so it never picks up node `ab`.

## Byte-level example

Graph `social`, edge `ada -FOLLOWS-> bob` with properties `{"since":2020}`:

```
outgoing key   00 67 65 00 73 6f 63 69 61 6c 00 61 64 61 00 46 4f 4c 4c 4f 57 53 00 62 6f 62
               \0  g  e \0  s  o  c  i  a  l \0  a  d  a \0  F  O  L  L  O  W  S \0  b  o  b
         value {"since":2020}

incoming key   00 67 72 00 73 6f 63 69 61 6c 00 62 6f 62 00 46 4f 4c 4c 4f 57 53 00 61 64 61
               \0  g  r \0  s  o  c  i  a  l \0  b  o  b \0  F  O  L  L  O  W  S \0  a  d  a
         value (empty)
```

## Atomicity

- **Add or remove an edge:** both keys go in one engine batch (#70), so
  after a `kill -9` both are there or neither is.
- **Remove a node:** the node key and both keys of every edge into or out
  of it go in one batch. A self-loop is deleted once. A node whose removal
  would exceed one batch (16 MiB of log, roughly 100,000 edges with short
  ids) is refused with `GraphError::TooLarge` and left whole. Remove some
  of its edges first.
- **Add an edge:** both nodes must exist. The write locks both ends, so a
  node can't be removed between that check and the write, which would
  leave a dangling edge.

Deletes leave tombstones until compaction. After you remove a hub node,
scans over its old edge range stay slower until then.

## Reading neighbours (#98)

`Engine::graph_neighbours(graph, id, Dir::Out | Dir::In, label)` streams a
node's edges in (label, id) order. It fetches pages of 256 rows (or 1 MiB),
and holds no lock between pages, so writers carry on while it's open. It
isn't a snapshot: an edge written behind its cursor isn't seen, and one
ahead of it is. `graph_neighbours_page` is the page underneath, resumed
from a `(label, id)` cursor. Incoming rows carry no properties, since those
live on the outgoing key. `graph_edge` reads them.

The REPL works on graph `default` until `use <graph>`:

```
db> node ada {"name": "Ada"}
db> node bob
db> node bob {}
db> edge ada FOLLOWS bob {"since": 2020}
db> out ada
  -FOLLOWS-> bob {"since":2020}
db> in bob
  <-FOLLOWS- ada
db> rmnode ada
```

## Traversals (#99)

`Engine::graph_traverse(graph, &Traversal)` walks out from one start node.
Each hop sets its direction (`Out`, `In` or `Both`) and an optional label,
for 1 to 16 hops.

- **`Mode::KHop`** returns pattern matches: the nodes at the end of exactly
  `hops.len()` hops, each hop matching its own spec. Nodes are de-duplicated
  per depth, not across the walk, so a shortcut that reaches a node at hop 1
  doesn't hide the full pattern reaching it at hop 2.
- **`Mode::Bfs`** returns every node reached at depth 1 to `hops.len()`,
  each once, at its shortest depth.
- **Cycles and self-loops** end: Bfs never revisits a node, and KHop stops
  after the last hop.
- **Property filter:** an optional `{field, equals}` checked on result
  nodes only: the last hop's nodes in KHop, every reached node in Bfs. A
  node removed during the walk doesn't match. Without a filter, a far node
  removed mid-walk can still come back as a result.
- **`Both`** reads a node's outgoing edges, then its incoming ones.

Each result is a `Path` from the start, with one *witness* path per node:
the first path found to it, which is a shortest one. It isn't every path.
Every step records its label and which way the edge was followed. Results
come in discovery order: level by level, and within a level, each parent's
edges in key order.

**Limits.** These are `max_visits` (default 100k, at most 1M),
`max_results` (1,000 / 100k), `max_result_bytes` (ids and labels across
the paths, 4 MiB / 16 MiB) and `timeout` (2 s / 60 s). Ids are held once
however often they're seen, so memory follows the visits and the result
bytes. Every edge row read
counts as one visit, and so does each property read the filter makes. Pages
are fetched no further than the budget left. Looking up the start node
isn't counted. A budget used up exactly at the end of a depth stops the
walk at the next node, even if that node has no edges: the walk can't know
without reading. Reaching a limit returns what
was found with `truncated: true`, the reason, and the depth that was
running. Exactly `max_results` matches is not truncated. Per depth,
`HopStats` records rows and bytes read, new nodes, how many the filter
dropped, and elapsed time: the raw numbers a trace is drawn from.

**Consistency.** Edges are read a page at a time, and each page takes and
drops the read lock, so a walk never blocks writers. A writer can add or
remove edges between pages, so a walk may miss an edge added while it runs,
or follow one whose far node was just removed. Point-in-time traversals
wait on MVCC snapshots (#37). A node with many edges that was just removed
still costs scan time for its tombstones until compaction drops them, and
the visit budget doesn't see that time.

**Over the wire.** GRAPH_TRAVERSE (protocol version 3) runs a traversal on
the server, with its limits clamped to 100k visits, 1,000 results, 3 s
and 4 MiB of path bytes,
and its answer cut to one response frame (reason "size"); see
[protocol.md](protocol.md#traversals). The Rust client calls it
`Client::traverse`.

## Tests

- `src/graph/tests.rs`: key order and isolation, cascades (including at
  and one past the 16 MiB limit), concurrent removes and adds, and a crash
  injected at every write of a workload.
- `src/graph/tests.rs` also runs a randomized model test against an
  in-memory `BTreeMap` graph. Random writes are mixed with flush,
  compaction, reopen and simulated power loss, and every node's neighbours
  are compared in both directions, with and without a label filter, read
  whole and page by page.
- `tests/graph_crash.rs`: `kill -9` a 4-thread random writer in a loop.
  After every kill it checks that every edge has both keys and both nodes,
  then checks again after a flush and a compaction.
