//! Leader election (#24): who is in charge, and what happens when they
//! disappear. Log replication (#25): how the leader's log becomes everyone's.
//! `docs/raft.md` has the design.
//!
//! [`Node`] is a state machine. It has no threads and no sockets: a driver
//! hands it messages ([`Node::step`]) and calls [`Node::tick`] when
//! [`Node::next_deadline`] passes, then sends whatever comes back. The same
//! code runs under a simulator and, later, over TCP (#207).
//!
//! The rule everything rests on is **persist, then speak**: a new term or
//! vote is durable before any message that depends on it is returned. A node
//! that forgot a vote could vote twice in one term and elect two leaders. The
//! same goes for entries: a follower says it has them only once they are
//! fsynced, since the leader will count that copy as safe.
//!
//! A driver must step every message it has waiting before it calls `tick`.
//! Otherwise a node that was busy could start an election while the votes,
//! or the heartbeat, that make it unnecessary sit unread.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::ops::Range;
use std::time::Duration;

use super::storage::{
    frame_body, Entry, HardState, Index, NodeId, RaftStorage, Term, MAX_FRAME_BODY,
};
use crate::env::EnvRef;

/// About how much log one message carries. An entry bigger than this goes
/// alone.
const APPEND_BYTES: usize = 1 << 20;

#[derive(Clone, Debug)]
pub struct Config {
    pub id: NodeId,
    /// Every node that votes, this one included.
    pub voters: BTreeSet<NodeId>,
    /// A follower that hears nothing for a random time in
    /// `[election_min, election_max)` starts an election. The randomness is
    /// what keeps nodes from splitting the vote forever.
    ///
    /// `election_min` has to be well above a round trip plus the two fsyncs
    /// a voter makes. Votes that take longer arrive after the candidate has
    /// given up, and no one is ever elected.
    ///
    /// A leader's own fsync counts too. While it runs, nothing is sent, so
    /// one that takes longer than this can cost the leader its place.
    pub election_min: Duration,
    pub election_max: Duration,
    /// How often a leader says it is alive.
    pub heartbeat: Duration,
}

impl Config {
    /// The usual timings: elections after 150-300ms, a heartbeat every 50ms.
    pub fn new(id: NodeId, voters: impl IntoIterator<Item = NodeId>) -> Config {
        Config {
            id,
            voters: voters.into_iter().collect(),
            election_min: Duration::from_millis(150),
            election_max: Duration::from_millis(300),
            heartbeat: Duration::from_millis(50),
        }
    }

    fn check(&self) -> io::Result<()> {
        let bad = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, why.to_string()));
        if !self.voters.contains(&self.id) {
            return bad("a raft node must be one of its cluster's voters");
        }
        if self.election_min >= self.election_max {
            return bad("the raft election timeout needs a range: min must be below max");
        }
        // the random part is drawn in nanoseconds, as a u64
        if u64::try_from(self.election_max.as_nanos()).is_err() {
            return bad("the raft election timeout is too long");
        }
        // a follower should survive a lost heartbeat or two
        if self.heartbeat.is_zero() || self.heartbeat > self.election_min / 3 {
            return bad("the raft heartbeat must be above 0 and at most a third of election_min");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Role {
    Follower { leader: Option<NodeId> },
    Candidate { votes: BTreeSet<NodeId> },
    Leader,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub from: NodeId,
    pub to: NodeId,
    /// The sender's term.
    pub term: Term,
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// "Vote for me." Carries where the candidate's log ends.
    RequestVote {
        last_index: Index,
        last_term: Term,
    },
    VoteReply {
        granted: bool,
    },
    /// "I lead this term, and these entries follow the one at `prev_index`,
    /// which has term `prev_term`." Without entries it's a heartbeat, which
    /// still checks that the logs agree at `prev_index`.
    Append {
        /// Counts up with every append of one leadership.
        seq: u64,
        prev_index: Index,
        prev_term: Term,
        entries: Vec<Entry>,
    },
    AppendReply {
        /// Both copied from the append this answers.
        seq: u64,
        prev_index: Index,
        result: AppendResult,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendResult {
    /// The logs are the same up to this index, and that much is durable
    /// here. It is the last entry the append covered, not the end of our
    /// log: what comes after it may be a tail the leader doesn't have.
    Matched(Index),
    /// No entry of `prev_term` at `prev_index`. The logs may agree at
    /// `hint`; between the two they can't be shown to.
    Rejected { hint: Index },
    /// The append is from an old term. The reply's term is the newer one,
    /// which is how a replaced leader finds out.
    StaleTerm,
}

/// Why [`Node::propose`] added nothing.
#[derive(Debug)]
pub enum ProposeError {
    /// Only the leader takes writes. This is who that is, if known.
    NotLeader { leader: Option<NodeId> },
    /// The batch is over [`MAX_FRAME_BODY`]. Nothing was written.
    TooLarge { bytes: usize },
    /// The node has stopped, now or earlier. The entries may or may not be
    /// in its log.
    Stopped(io::Error),
}

impl fmt::Display for ProposeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProposeError::NotLeader { leader: Some(id) } => {
                write!(f, "not the raft leader; node {id} is")
            }
            ProposeError::NotLeader { leader: None } => {
                write!(f, "not the raft leader, and none is known")
            }
            ProposeError::TooLarge { bytes } => write!(
                f,
                "a raft batch of {bytes} bytes is over the limit of {MAX_FRAME_BODY}; split it"
            ),
            ProposeError::Stopped(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ProposeError {}

/// What the driver has to do after a call.
#[must_use]
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub messages: Vec<Message>,
}

/// What a leader knows about one peer. Not stored: a new leader finds it out
/// again.
#[derive(Clone, Copy, Debug)]
struct Progress {
    /// The first entry to send next.
    next: Index,
    /// The peer's log is ours, durably, up to here.
    matched: Index,
    /// The append with entries that is still unanswered. One at a time.
    in_flight: Option<u64>,
}

/// One member of a Raft cluster.
///
/// After any error the node is **dead**: every later call fails, and it must
/// be restarted from its storage. What it holds in memory may no longer
/// match what it promised on disk.
pub struct Node {
    cfg: Config,
    storage: RaftStorage,
    env: EnvRef,
    role: Role,
    // the next election for a follower or candidate, the next heartbeat for
    // a leader
    deadline: Duration,
    // while leading: the last append's number, and every peer's progress
    seq: u64,
    peers: BTreeMap<NodeId, Progress>,
    malformed: u64,
    failed: Option<(io::ErrorKind, String)>,
}

impl fmt::Debug for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Node")
            .field("id", &self.cfg.id)
            .field("term", &self.term())
            .field("role", &self.role)
            .field("failed", &self.failed.is_some())
            .finish()
    }
}

impl Node {
    /// Always starts as a follower with a whole timeout ahead of it, whatever
    /// it was before it stopped. `env` provides the clock and randomness.
    pub fn new(cfg: Config, storage: RaftStorage, env: EnvRef) -> io::Result<Node> {
        cfg.check()?;
        if storage.id() != cfg.id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "raft node {} was given node {}'s storage",
                    cfg.id,
                    storage.id()
                ),
            ));
        }
        let mut node = Node {
            cfg,
            storage,
            env,
            role: Role::Follower { leader: None },
            deadline: Duration::ZERO,
            seq: 0,
            peers: BTreeMap::new(),
            malformed: 0,
            failed: None,
        };
        node.reset_election_timer();
        Ok(node)
    }

    pub fn id(&self) -> NodeId {
        self.cfg.id
    }

    pub fn role(&self) -> &Role {
        &self.role
    }

    pub fn term(&self) -> Term {
        self.storage.hard_state().term
    }

    /// The log, to read from.
    pub fn storage(&self) -> &RaftStorage {
        &self.storage
    }

    /// How many appends were dropped because no correct leader sends them.
    pub fn malformed(&self) -> u64 {
        self.malformed
    }

    /// When `tick` next has something to do, on the clock of `Env::now`.
    pub fn next_deadline(&self) -> Duration {
        self.deadline
    }

    /// Does what is due: an election, or a round of heartbeats. Calling it
    /// early is harmless.
    pub fn tick(&mut self) -> io::Result<Output> {
        self.guard(|n| n.tick_inner())
    }

    /// Handles one message from a peer.
    pub fn step(&mut self, m: Message) -> io::Result<Output> {
        self.guard(|n| n.step_inner(m))
    }

    /// Adds `data` to the leader's log, one entry each, and sends them on.
    /// The batch is one fsync, so many writes at once cost what one does.
    /// Returns the indexes they got, in this node's current term.
    ///
    /// The entries are durable here and **nowhere else yet**: a new leader
    /// may still erase them. They are safe once committed (#26).
    pub fn propose(&mut self, data: Vec<Vec<u8>>) -> Result<(Range<Index>, Output), ProposeError> {
        self.alive().map_err(ProposeError::Stopped)?;
        match self.role {
            Role::Leader => {}
            Role::Follower { leader } => return Err(ProposeError::NotLeader { leader }),
            Role::Candidate { .. } => return Err(ProposeError::NotLeader { leader: None }),
        }
        let first = self.storage.last_index() + 1;
        let term = self.term();
        let entries: Vec<Entry> = (first..)
            .zip(data)
            .map(|(index, data)| Entry { term, index, data })
            .collect();
        let added = first..first + entries.len() as u64;
        if entries.is_empty() {
            return Ok((added, Output::default()));
        }
        let bytes = frame_body(&entries);
        if bytes > MAX_FRAME_BODY {
            return Err(ProposeError::TooLarge { bytes });
        }
        let out = self.guard(|n| {
            n.storage.append(&entries)?;
            // the fsync may have outlasted the heartbeat, and a caller that
            // proposes without a break would never get to `tick`
            if n.env.now() >= n.deadline {
                return n.send_round();
            }
            let peers: Vec<NodeId> = n.peers.keys().copied().collect();
            let mut out = Vec::new();
            for to in peers {
                out.extend(n.send_entries(to)?);
            }
            Ok(out)
        });
        Ok((added, out.map_err(ProposeError::Stopped)?))
    }

    fn alive(&self) -> io::Result<()> {
        match &self.failed {
            None => Ok(()),
            Some((kind, why)) => Err(io::Error::new(
                *kind,
                format!("raft node stopped after an earlier error ({why}); restart to recover"),
            )),
        }
    }

    fn guard(
        &mut self,
        f: impl FnOnce(&mut Node) -> io::Result<Vec<Message>>,
    ) -> io::Result<Output> {
        self.alive()?;
        match f(self) {
            Ok(messages) => Ok(Output { messages }),
            Err(e) => {
                self.failed = Some((e.kind(), e.to_string()));
                Err(e)
            }
        }
    }

    fn tick_inner(&mut self) -> io::Result<Vec<Message>> {
        if self.env.now() < self.deadline {
            return Ok(Vec::new());
        }
        if self.role == Role::Leader {
            return self.send_round();
        }
        self.start_election()
    }

    fn start_election(&mut self) -> io::Result<Vec<Message>> {
        let id = self.cfg.id;
        // Term::MAX is never used, so that a term can always be compared
        // with a later one
        let next = self.term().checked_add(1).filter(|&t| t != Term::MAX);
        let term =
            next.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "raft terms exhausted"))?;
        self.storage.set_hard_state(HardState {
            term,
            voted_for: Some(id),
        })?;
        let votes = BTreeSet::from([id]);
        if self.has_quorum(&votes) {
            return self.become_leader();
        }
        self.role = Role::Candidate { votes };
        self.reset_election_timer();
        Ok(self.to_peers(Body::RequestVote {
            last_index: self.storage.last_index(),
            last_term: self.storage.last_term(),
        }))
    }

    fn step_inner(&mut self, m: Message) -> io::Result<Vec<Message>> {
        // before its term is looked at: a stranger can't push ours up
        if m.to != self.cfg.id
            || m.from == self.cfg.id
            || !self.cfg.voters.contains(&m.from)
            || m.term == Term::MAX
        {
            return Ok(Vec::new());
        }
        if let Body::Append {
            prev_index,
            prev_term,
            entries,
            ..
        } = &m.body
        {
            // no correct leader sends this, so its term isn't taken either
            if !well_formed(m.term, *prev_index, *prev_term, entries) {
                self.malformed += 1;
                return Ok(Vec::new());
            }
        }
        if m.term < self.term() {
            // an old request still gets an answer: that's how its sender
            // finds out it is behind. An old reply means nothing now.
            return Ok(match m.body {
                Body::RequestVote { .. } => self.reply(m.from, Body::VoteReply { granted: false }),
                Body::Append {
                    seq, prev_index, ..
                } => self.reply(
                    m.from,
                    Body::AppendReply {
                        seq,
                        prev_index,
                        result: AppendResult::StaleTerm,
                    },
                ),
                Body::VoteReply { .. } | Body::AppendReply { .. } => Vec::new(),
            });
        }
        match m.body {
            Body::RequestVote {
                last_index,
                last_term,
            } => {
                let hs = self.storage.hard_state();
                let voted_for = if m.term > hs.term { None } else { hs.voted_for };
                // a candidate missing entries we have could, as leader,
                // erase ones that are already committed
                let up_to_date = (last_term, last_index)
                    >= (self.storage.last_term(), self.storage.last_index());
                let granted = up_to_date && voted_for.is_none_or(|v| v == m.from);
                // the term and the vote together, in one write
                self.adopt(HardState {
                    term: m.term,
                    voted_for: if granted { Some(m.from) } else { voted_for },
                })?;
                if granted {
                    // only a granted vote buys the candidate time: one that
                    // can't win must not hold up a node that can
                    self.reset_election_timer();
                }
                Ok(self.reply(m.from, Body::VoteReply { granted }))
            }
            Body::VoteReply { granted } => {
                self.adopt_term(m.term)?;
                if let Role::Candidate { votes } = &mut self.role {
                    if granted {
                        votes.insert(m.from);
                        let votes = votes.clone();
                        if self.has_quorum(&votes) {
                            return self.become_leader();
                        }
                    }
                }
                Ok(Vec::new())
            }
            Body::Append {
                seq,
                prev_index,
                prev_term,
                entries,
            } => {
                self.adopt_term(m.term)?;
                let known = match &self.role {
                    Role::Leader => Some(self.cfg.id),
                    Role::Follower { leader } => *leader,
                    Role::Candidate { .. } => None,
                };
                if let Some(known) = known.filter(|&l| l != m.from) {
                    // Raft promises this can't happen; carrying on would
                    // turn a broken promise into lost data
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "two raft leaders in term {}: nodes {known} and {}",
                            m.term, m.from
                        ),
                    ));
                }
                self.role = Role::Follower {
                    leader: Some(m.from),
                };
                let result = self.take_entries(prev_index, prev_term, &entries)?;
                // after the write, and for a rejection too: the leader is
                // alive, and needs the time to find where our logs agree
                self.reset_election_timer();
                Ok(self.reply(
                    m.from,
                    Body::AppendReply {
                        seq,
                        prev_index,
                        result,
                    },
                ))
            }
            Body::AppendReply {
                seq,
                prev_index,
                result,
            } => {
                self.adopt_term(m.term)?;
                if self.role != Role::Leader {
                    return Ok(Vec::new());
                }
                self.on_append_reply(m.from, seq, prev_index, result)
            }
        }
    }

    /// The follower's side. The entries go in only behind an entry the
    /// leader has too: by induction, everything before it is then the same.
    fn take_entries(
        &mut self,
        prev_index: Index,
        prev_term: Term,
        entries: &[Entry],
    ) -> io::Result<AppendResult> {
        if self.storage.term_at(prev_index) != Some(prev_term) {
            // our log is too short, or has another term there. In that case
            // skip the whole term, or a long one would cost a round trip per
            // entry.
            let hint = self.storage.before_term_of(prev_index);
            return Ok(AppendResult::Rejected {
                hint: hint.unwrap_or_else(|| self.storage.last_index()),
            });
        }
        self.storage.append_after(prev_index, entries)?;
        Ok(AppendResult::Matched(prev_index + entries.len() as u64))
    }

    /// The leader's side.
    fn on_append_reply(
        &mut self,
        from: NodeId,
        seq: u64,
        prev_index: Index,
        result: AppendResult,
    ) -> io::Result<Vec<Message>> {
        let last = self.storage.last_index();
        let sent = self.seq;
        let Some(p) = self.peers.get_mut(&from).filter(|_| seq <= sent) else {
            return Ok(Vec::new());
        };
        // an answer to something older than the append in flight. A later one
        // means that append, or its answer, was lost.
        let old = p.in_flight.is_some_and(|f| seq < f);
        match result {
            AppendResult::Matched(i) if i <= last => {
                p.matched = p.matched.max(i);
                p.next = p.next.max(p.matched + 1);
            }
            // a late rejection must not undo what we have learned since
            AppendResult::Rejected { hint }
                if !old && prev_index + 1 == p.next && prev_index > p.matched =>
            {
                // always goes down, and never below what is known to match
                p.next = hint.saturating_add(1).clamp(p.matched + 1, prev_index);
            }
            AppendResult::Rejected { .. } => {}
            AppendResult::Matched(_) | AppendResult::StaleTerm => return Ok(Vec::new()),
        }
        if old {
            return Ok(Vec::new());
        }
        p.in_flight = None;
        Ok(Vec::from_iter(self.send_entries(from)?))
    }

    fn adopt_term(&mut self, term: Term) -> io::Result<()> {
        if term == self.term() {
            return Ok(());
        }
        self.adopt(HardState {
            term,
            voted_for: None,
        })
    }

    /// Stores `hs`; if its term is new, whatever we were in the old one is
    /// over. The role changes only once the write is durable.
    fn adopt(&mut self, hs: HardState) -> io::Result<()> {
        let newer = hs.term > self.term();
        self.storage.set_hard_state(hs)?;
        if newer {
            let led = self.role == Role::Leader;
            self.role = Role::Follower { leader: None };
            if led {
                // its deadline was for a heartbeat, not an election
                self.reset_election_timer();
            }
        }
        Ok(())
    }

    fn become_leader(&mut self) -> io::Result<Vec<Message>> {
        self.role = Role::Leader;
        self.seq = 0;
        // guess that everyone has our whole log; a rejection corrects it
        let start = Progress {
            next: self.storage.last_index() + 1,
            matched: 0,
            in_flight: None,
        };
        let peers = self.cfg.voters.iter().filter(|&&v| v != self.cfg.id);
        self.peers = peers.map(|&v| (v, start)).collect();
        // at once, before anyone else times out
        self.send_round()
    }

    /// Something to every peer: entries where they are due, and otherwise a
    /// heartbeat.
    fn send_round(&mut self) -> io::Result<Vec<Message>> {
        let peers: Vec<NodeId> = self.peers.keys().copied().collect();
        let mut out = Vec::new();
        for to in peers {
            let m = match self.send_entries(to)? {
                Some(m) => m,
                None => self.append_message(to, Vec::new()),
            };
            out.push(m);
        }
        self.deadline = self.env.now() + self.cfg.heartbeat;
        Ok(out)
    }

    /// The next entries for `to`, unless it has them all or still owes an
    /// answer for the last ones.
    fn send_entries(&mut self, to: NodeId) -> io::Result<Option<Message>> {
        let p = self.peers[&to];
        let end = self.storage.last_index() + 1;
        if p.in_flight.is_some() || p.next >= end {
            return Ok(None);
        }
        let entries = self.storage.entries(p.next, end, APPEND_BYTES)?;
        let m = self.append_message(to, entries);
        self.peers.get_mut(&to).expect("a peer").in_flight = Some(self.seq);
        Ok(Some(m))
    }

    fn append_message(&mut self, to: NodeId, entries: Vec<Entry>) -> Message {
        self.seq += 1;
        let prev_index = self.peers[&to].next - 1;
        let prev_term = self.storage.term_at(prev_index);
        let body = Body::Append {
            seq: self.seq,
            prev_index,
            prev_term: prev_term.expect("next is in or just past the log"),
            entries,
        };
        self.message(to, body)
    }

    fn has_quorum(&self, votes: &BTreeSet<NodeId>) -> bool {
        votes.len() > self.cfg.voters.len() / 2
    }

    // Reads the clock itself, so it counts from after any write that came
    // first: a slow disk can't use up the timeout.
    fn reset_election_timer(&mut self) {
        let range = (self.cfg.election_max - self.cfg.election_min).as_nanos() as u64;
        let extra = Duration::from_nanos(self.env.next_u64() % range);
        self.deadline = self.env.now() + self.cfg.election_min + extra;
    }

    fn to_peers(&self, body: Body) -> Vec<Message> {
        let peers = self.cfg.voters.iter().filter(|&&v| v != self.cfg.id);
        peers.map(|&to| self.message(to, body.clone())).collect()
    }

    fn reply(&self, to: NodeId, body: Body) -> Vec<Message> {
        vec![self.message(to, body)]
    }

    fn message(&self, to: NodeId, body: Body) -> Message {
        Message {
            from: self.cfg.id,
            to,
            term: self.term(),
            body,
        }
    }
}

/// Whether a leader of `term` could have sent this append. Storage refuses
/// such entries as well, but as an error, and that would stop the node.
fn well_formed(term: Term, prev_index: Index, prev_term: Term, entries: &[Entry]) -> bool {
    let mut last = (prev_index, prev_term);
    for e in entries {
        if last.0.checked_add(1) != Some(e.index) || e.term < last.1 {
            return false;
        }
        last = (e.index, e.term);
    }
    // terms only go up, so the last is the highest
    last.1 <= term && (prev_index > 0 || prev_term == 0) && frame_body(entries) <= MAX_FRAME_BODY
}

#[cfg(test)]
mod tests;
