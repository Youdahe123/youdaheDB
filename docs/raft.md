# Raft

Each shard will be replicated by its own Raft group ([#54](https://github.com/Youdahe123/youdaheDB/issues/54)).
This is the design of what exists in `src/raft`, and why it is that way.

| Part | Issue | State |
|---|---|---|
| Durable term, vote and log | #23 | done |
| Leader election | #24 | done |
| Log replication | #25 | done |
| Commit index, applying to the engine | #26 | not yet: nothing uses Raft to store data |
| Snapshots | #27 | not yet |
| TCP between nodes | #207 | not yet |

## Shape

`Node` is a state machine with no threads and no sockets. A driver gives it
messages (`step`), time (`tick`) and writes (`propose`), and sends the messages
that come back. The same code runs in the tests' simulated cluster, with virtual
clocks and disks that lose power, and later over TCP.

- A driver steps every message it has waiting before it calls `tick`.
- After any I/O error the node is dead and must be restarted from disk.

**Persist, then speak.** A term, a vote or an entry is fsynced before any message
that depends on it is returned. Everything below relies on that.

## Storage

`RaftStorage` keeps the term and vote in one file that is replaced atomically,
and the log in segments of checksummed frames. One `append` is one frame and one
fsync. A torn last frame was never acknowledged, so recovery drops it. Other
damage is an error, never a reset. The details are at the top of
`src/raft/storage.rs`.

## Elections

A follower that hears nothing for a random 150-300ms asks for votes in a new
term. A node votes once per term, and only for a candidate whose log is at least
as new as its own. A majority wins. Leaders send something every 50ms.

## Replication

    Append       { seq, prev_index, prev_term, entries }
    AppendReply  { seq, prev_index, Matched(index) | Rejected { hint } | StaleTerm }

A heartbeat is an `Append` without entries.

### Follower

1. Drops an append no correct leader could send (gaps, terms that fall or pass
   the leader's, over 16 MiB), before taking its term. `malformed()` counts them.
2. If its entry at `prev_index` doesn't have `prev_term`, it rejects and writes
   nothing. `hint` is where to try next: the end of its log if that is short, or
   else just before the whole term that conflicts. So repair costs a round trip
   per differing term, not per entry.
3. Otherwise it skips the entries it has, cuts its log at the first conflict,
   adds the rest, fsyncs, and answers `Matched`.

`Matched` names the last entry the append covered, not the end of the log. A
follower can have a tail the leader doesn't, and the leader must not count it.

It resets its election timer in both cases, after the write: a leader that is
still finding where the logs agree is alive.

### Leader

For each peer it keeps `next` (what to send), `matched` (what the peer has,
durably) and `in_flight` (the append with entries that is unanswered). None of it
is stored; a new leader guesses that everyone has its whole log and is corrected.

- **One append with entries at a time per peer**, of about 1 MiB. Writes that
  arrive meanwhile go together in the next one. In between, heartbeats go out as
  usual.
- `seq` tells answers apart. One older than the append in flight can raise
  `matched` and nothing else. A newer one means the append was lost: send again.
- `matched` never goes down. A rejection always lowers `next`, never to
  `matched` or below, so repair ends.

`propose` takes a batch, writes it with one fsync, then sends it. An entry it
returned is **not yet safe**: until #26 commits it, a new leader may erase it.

## Known limits

- A leader sends nothing while it fsyncs. One fsync over 150ms can cost it its
  place. No data is lost, but there is an election.
- While repairing, each try carries up to 1 MiB that may be rejected.
- A cut-off leader doesn't notice (#209), and a node that was cut off can force
  an election when it returns (#208).

## For the next parts

- **#26**: `Append` gets a commit index; a follower uses the smaller of it and
  `prev_index + entries.len()`. A leader commits only entries of its own term, so
  it adds an empty one when elected. An engine batch can be 16 MiB, which doesn't
  fit in an entry.
- **#27**: when `next` is before the first entry the leader still has, it must
  send a snapshot. A follower whose snapshot is past `prev_index` must not reject.
- **#207**: messages between two nodes should arrive in order. A large entry on
  its way has to count as hearing from the leader.

## Tests

`src/raft/node/tests` checks each rule alone, the logs of figure 7 in the Raft
paper, and whole clusters under loss, delay, duplication, one-way cuts, uneven
clocks, and power loss inside a write. After every step it checks: one leader
per term, one vote per term, a leader never changes its own log, entries with the
same index and term are the same all the way down, and nobody loses what they
acknowledged. Nodes with planted bugs show that the checks work.
`tests/qa_raft_node.rs` runs three nodes on real disks and clocks.
