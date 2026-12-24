//! Leader election (#24): who is in charge, and what happens when they
//! disappear.
//!
//! [`Node`] is a state machine. It has no threads and no sockets: a driver
//! hands it messages ([`Node::step`]) and calls [`Node::tick`] when
//! [`Node::next_deadline`] passes, then sends whatever comes back. The same
//! code runs under a simulator and, later, over TCP (#207).
//!
//! The rule everything rests on is **persist, then speak**: a new term or
//! vote is durable before any message that depends on it is returned. A node
//! that forgot a vote could vote twice in one term and elect two leaders.
//!
//! A driver must step every message it has waiting before it calls `tick`.
//! Otherwise a node that was busy could start an election while the votes,
//! or the heartbeat, that make it unnecessary sit unread.

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::time::Duration;

use super::storage::{HardState, Index, NodeId, RaftStorage, Term};
use crate::env::EnvRef;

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
    /// "I lead this term." #25 gives it entries.
    Heartbeat,
    /// Lets a leader that was replaced learn the newer term.
    HeartbeatReply,
}

/// What the driver has to do after a call.
#[must_use]
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub messages: Vec<Message>,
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

    fn guard(
        &mut self,
        f: impl FnOnce(&mut Node) -> io::Result<Vec<Message>>,
    ) -> io::Result<Output> {
        if let Some((kind, why)) = &self.failed {
            return Err(io::Error::new(
                *kind,
                format!("raft node stopped after an earlier error ({why}); restart to recover"),
            ));
        }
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
            return Ok(self.send_heartbeats());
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
            return Ok(self.become_leader());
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
        if m.term < self.term() {
            // an old request still gets an answer: that's how its sender
            // finds out it is behind. An old reply means nothing now.
            return Ok(match m.body {
                Body::RequestVote { .. } => self.reply(&m, Body::VoteReply { granted: false }),
                Body::Heartbeat => self.reply(&m, Body::HeartbeatReply),
                Body::VoteReply { .. } | Body::HeartbeatReply => Vec::new(),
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
                Ok(self.reply(&m, Body::VoteReply { granted }))
            }
            Body::VoteReply { granted } => {
                self.adopt_term(m.term)?;
                if let Role::Candidate { votes } = &mut self.role {
                    if granted {
                        votes.insert(m.from);
                        let votes = votes.clone();
                        if self.has_quorum(&votes) {
                            return Ok(self.become_leader());
                        }
                    }
                }
                Ok(Vec::new())
            }
            Body::Heartbeat => {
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
                self.reset_election_timer();
                Ok(self.reply(&m, Body::HeartbeatReply))
            }
            Body::HeartbeatReply => {
                self.adopt_term(m.term)?;
                Ok(Vec::new())
            }
        }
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

    fn become_leader(&mut self) -> Vec<Message> {
        self.role = Role::Leader;
        // at once, before anyone else times out
        self.send_heartbeats()
    }

    fn send_heartbeats(&mut self) -> Vec<Message> {
        self.deadline = self.env.now() + self.cfg.heartbeat;
        self.to_peers(Body::Heartbeat)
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

    fn reply(&self, m: &Message, body: Body) -> Vec<Message> {
        vec![self.message(m.from, body)]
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

#[cfg(test)]
mod tests;
