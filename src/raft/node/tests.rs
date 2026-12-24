//! Elections, one rule at a time and then a whole simulated cluster: every
//! node has its own disk, clock and randomness, and the network is a queue
//! that can delay, reorder, drop, duplicate and cut.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use super::*;
use crate::env::dying::{Dying, DyingEnv};
use crate::env::{Env, MemEnv};
use crate::raft::Entry;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

const MS: Duration = Duration::from_millis(1);

fn dir() -> &'static Path {
    Path::new("raft")
}

fn node_on(env: EnvRef, id: NodeId, n: u64) -> io::Result<Node> {
    let storage = RaftStorage::open(&env, dir(), id)?;
    Node::new(Config::new(id, 1..=n), storage, env)
}

fn start(m: &Arc<MemEnv>, id: NodeId, n: u64) -> Node {
    node_on(m.clone(), id, n).unwrap()
}

fn mem(seed: u64) -> Arc<MemEnv> {
    Arc::new(MemEnv::new(seed))
}

fn msg(from: NodeId, to: NodeId, term: Term, body: Body) -> Message {
    Message {
        from,
        to,
        term,
        body,
    }
}

fn ask(from: NodeId, to: NodeId, term: Term, last: (Term, Index)) -> Message {
    msg(
        from,
        to,
        term,
        Body::RequestVote {
            last_term: last.0,
            last_index: last.1,
        },
    )
}

fn granted(o: &Output) -> bool {
    match o.messages[..] {
        [Message {
            body: Body::VoteReply { granted },
            ..
        }] => granted,
        ref m => panic!("not one vote reply: {m:?}"),
    }
}

fn time_out(m: &MemEnv, n: &mut Node) -> Output {
    m.advance(n.next_deadline().saturating_sub(m.now()));
    n.tick().unwrap()
}

/// Node 1 of `n`, made leader of term 1 by node 2's vote.
fn leader(m: &Arc<MemEnv>, n: u64) -> Node {
    let mut node = start(m, 1, n);
    let _ = time_out(m, &mut node);
    let o = node
        .step(msg(2, 1, 1, Body::VoteReply { granted: true }))
        .unwrap();
    assert_eq!(node.role(), &Role::Leader);
    assert_eq!(o.messages.len() as u64, n - 1);
    assert!(o.messages.iter().all(|m| m.body == Body::Heartbeat));
    node
}

// ---- one node ----

#[test]
fn a_config_that_cant_work_is_refused() {
    let bad: [fn(&mut Config); 6] = [
        |c| c.voters = BTreeSet::from([2, 3]),
        |c| c.election_max = c.election_min,
        |c| c.heartbeat = Duration::ZERO,
        |c| c.heartbeat = c.election_min,
        |c| c.id = 2, // someone else's storage
        // 2^64 ns wide: once cut to a u64 the range would be 0
        |c| c.election_max = c.election_min + Duration::new(18446744073, 709551616),
    ];
    for (i, f) in bad.iter().enumerate() {
        let env: EnvRef = mem(1);
        let mut c = Config::new(1, 1..=3);
        f(&mut c);
        let s = RaftStorage::open(&env, dir(), 1).unwrap();
        let err = Node::new(c, s, env).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "case {i}");
    }
}

#[test]
fn timeouts_are_random_and_in_range() {
    let m = mem(2);
    let mut n = start(&m, 1, 3);
    let mut seen = BTreeSet::new();
    for _ in 0..200 {
        n.reset_election_timer();
        let d = n.next_deadline() - m.now();
        assert!(d >= 150 * MS && d < 300 * MS, "{d:?}");
        seen.insert(d);
    }
    assert!(seen.len() > 190, "only {} different timeouts", seen.len());
}

#[test]
fn a_single_node_elects_itself() {
    let m = mem(3);
    let mut n = start(&m, 1, 1);
    assert_eq!(n.tick().unwrap(), Output::default());
    assert_eq!(time_out(&m, &mut n), Output::default());
    assert_eq!((n.role(), n.term()), (&Role::Leader, 1));
}

#[test]
fn an_election_needs_a_majority_of_different_nodes() {
    let m = mem(4);
    let mut n = start(&m, 1, 5);
    let o = time_out(&m, &mut n);
    assert_eq!(o.messages.len(), 4);
    let yes = |from| msg(from, 1, 1, Body::VoteReply { granted: true });
    for _ in 0..3 {
        let _ = n.step(yes(2)).unwrap(); // the network repeats itself
    }
    let _ = n
        .step(msg(3, 1, 1, Body::VoteReply { granted: false }))
        .unwrap();
    assert!(matches!(n.role(), Role::Candidate { .. }));
    let _ = n.step(yes(4)).unwrap();
    assert_eq!(n.role(), &Role::Leader);
}

#[test]
fn votes_from_an_old_election_dont_count() {
    let m = mem(5);
    let mut n = start(&m, 1, 3);
    let _ = time_out(&m, &mut n);
    let _ = time_out(&m, &mut n);
    assert_eq!(n.term(), 2);
    let late = msg(2, 1, 1, Body::VoteReply { granted: true });
    let _ = n.step(late.clone()).unwrap();
    assert!(matches!(n.role(), Role::Candidate { .. }));
    // nor to a node that isn't a candidate
    let mut f = start(&mem(6), 1, 3);
    let _ = f.step(late).unwrap();
    assert_eq!(f.role(), &Role::Follower { leader: None });
}

#[test]
fn one_vote_per_term_even_after_a_power_loss() {
    let m = mem(7);
    let mut n = start(&m, 3, 3);
    assert!(granted(&n.step(ask(1, 3, 1, (0, 0))).unwrap()));
    assert!(granted(&n.step(ask(1, 3, 1, (0, 0))).unwrap()), "a repeat");
    assert!(!granted(&n.step(ask(2, 3, 1, (0, 0))).unwrap()));
    drop(n);
    m.crash();
    let mut n = start(&m, 3, 3);
    assert!(!granted(&n.step(ask(2, 3, 1, (0, 0))).unwrap()));
    assert!(granted(&n.step(ask(2, 3, 2, (0, 0))).unwrap()), "new term");
}

#[test]
fn a_candidate_with_an_older_log_gets_no_vote() {
    // our log ends at term 2, index 3
    let cases = [
        ((2, 3), true),
        ((2, 4), true),
        ((3, 1), true), // shorter, but from a later term
        ((2, 2), false),
        ((1, 9), false), // longer, but from an older term
        ((0, 0), false),
    ];
    for (last, want) in cases {
        let m = mem(8);
        let env: EnvRef = m.clone();
        let mut s = RaftStorage::open(&env, dir(), 3).unwrap();
        s.set_hard_state(HardState {
            term: 2,
            voted_for: None,
        })
        .unwrap();
        let e = |term, index| Entry {
            term,
            index,
            data: Vec::new(),
        };
        s.append(&[e(1, 1), e(1, 2), e(2, 3)]).unwrap();
        let mut n = Node::new(Config::new(3, 1..=3), s, env).unwrap();
        let before = n.next_deadline();
        m.advance(MS);
        let o = n.step(ask(1, 3, 5, last)).unwrap();
        assert_eq!(granted(&o), want, "{last:?}");
        // the term is taken either way, but only a vote resets the timer
        assert_eq!(n.term(), 5);
        assert_eq!(n.next_deadline() != before, want, "{last:?}");
    }
}

#[test]
fn a_higher_term_makes_anyone_a_follower() {
    let bodies = [
        Body::RequestVote {
            last_index: 0,
            last_term: 0,
        },
        Body::VoteReply { granted: true },
        Body::Heartbeat,
        Body::HeartbeatReply,
    ];
    for body in bodies {
        let m = mem(9);
        let mut candidate = start(&m, 1, 3);
        let _ = time_out(&m, &mut candidate);
        let m2 = mem(10);
        for (m, mut n) in [(m, candidate), (m2.clone(), leader(&m2, 3))] {
            let _ = n.step(msg(3, 1, 9, body.clone())).unwrap();
            assert!(matches!(n.role(), Role::Follower { .. }), "{body:?}");
            assert_eq!(n.term(), 9);
            // no longer on a leader's heartbeat schedule
            assert!(n.next_deadline() > m.now() + 50 * MS, "{body:?}");
        }
    }
}

#[test]
fn an_old_leader_or_candidate_is_told_the_new_term() {
    let mut n = start(&mem(11), 1, 3);
    let _ = n.step(msg(2, 1, 5, Body::Heartbeat)).unwrap();
    let o = n.step(msg(3, 1, 4, Body::Heartbeat)).unwrap();
    assert_eq!(o.messages, [msg(1, 3, 5, Body::HeartbeatReply)]);
    let o = n.step(ask(3, 1, 4, (9, 9))).unwrap();
    assert_eq!(
        o.messages,
        [msg(1, 3, 5, Body::VoteReply { granted: false })]
    );
    assert_eq!(n.role(), &Role::Follower { leader: Some(2) });
}

#[test]
fn a_candidate_yields_to_the_leader_of_its_term() {
    let m = mem(12);
    let mut n = start(&m, 1, 3);
    let _ = time_out(&m, &mut n);
    let _ = n.step(msg(2, 1, 1, Body::Heartbeat)).unwrap();
    assert_eq!(n.role(), &Role::Follower { leader: Some(2) });
}

#[test]
fn two_leaders_in_one_term_stop_the_node() {
    let m = mem(13);
    let mut n = leader(&m, 3);
    let err = n.step(msg(3, 1, 1, Body::Heartbeat)).unwrap_err();
    assert!(err.to_string().contains("two raft leaders"), "{err}");
    m.advance(1000 * MS);
    assert!(n.tick().is_err(), "a stopped node must send nothing");

    let mut f = start(&mem(14), 1, 3);
    let _ = f.step(msg(2, 1, 1, Body::Heartbeat)).unwrap();
    assert!(f.step(msg(3, 1, 1, Body::Heartbeat)).is_err());
}

#[test]
fn strangers_and_the_last_term_are_ignored() {
    let mut n = start(&mem(15), 1, 3);
    for m in [
        msg(9, 1, 50, Body::Heartbeat),
        msg(1, 1, 50, Body::Heartbeat),
        msg(2, 3, 50, Body::Heartbeat),
        msg(2, 1, Term::MAX, Body::Heartbeat),
    ] {
        assert_eq!(n.step(m).unwrap(), Output::default());
        assert_eq!(n.term(), 0);
    }
}

#[test]
fn a_leader_whose_write_fails_goes_silent() {
    let m = mem(16);
    let dying = Dying::new(&m, u64::MAX);
    let mut n = node_on(Arc::new(DyingEnv(dying.clone())), 1, 3).unwrap();
    let _ = time_out(&m, &mut n);
    let _ = n
        .step(msg(2, 1, 1, Body::VoteReply { granted: true }))
        .unwrap();
    *dying.budget.lock().unwrap() = 0;
    assert!(n.step(ask(3, 1, 2, (0, 0))).is_err());
    m.advance(1000 * MS);
    let err = n.tick().unwrap_err();
    assert!(err.to_string().contains("restart"), "{err}");
}

#[test]
fn a_crash_at_any_write_never_takes_back_a_vote() {
    let mut told = 0;
    let mut died = 0;
    for budget in 0..60 {
        let m = mem(17);
        drop(start(&m, 3, 3));
        let dying = Dying::new(&m, budget);
        let vote = node_on(Arc::new(DyingEnv(dying.clone())), 3, 3)
            .and_then(|mut n| n.step(ask(1, 3, 1, (0, 0))));
        m.crash();
        let mut n = start(&m, 3, 3);
        let second = granted(&n.step(ask(2, 3, 1, (0, 0))).unwrap());
        match vote {
            Ok(o) => {
                assert!(granted(&o));
                assert!(!second, "budget {budget}: voted twice in term 1");
                told += 1;
            }
            Err(_) => died += 1,
        }
    }
    assert!(told > 0 && died > 0, "{told} told, {died} died");
}

#[test]
fn a_disk_slower_than_the_timeout_doesnt_block_elections() {
    let m = mem(18);
    let dying = Dying::new(&m, u64::MAX);
    let mut n = node_on(Arc::new(DyingEnv(dying.clone())), 1, 3).unwrap();
    // two fsyncs per vote: 400ms, past any election timeout
    let nanos = (200 * MS).as_nanos() as u64;
    dying.sync_nanos.store(nanos, Ordering::SeqCst);
    let t = m.now();
    let _ = time_out(&m, &mut n);
    assert!(m.now() - t >= 400 * MS, "the disk wasn't slow");
    assert!(n.next_deadline() >= m.now() + 150 * MS);
    assert_eq!(n.tick().unwrap(), Output::default());
    let _ = n
        .step(msg(2, 1, 1, Body::VoteReply { granted: true }))
        .unwrap();
    assert_eq!((n.role(), n.term()), (&Role::Leader, 1));
}

/// Storage in term 2 whose log holds entries of these terms.
fn storage_with(m: &Arc<MemEnv>, id: NodeId, terms: &[Term]) -> RaftStorage {
    let env: EnvRef = m.clone();
    let mut s = RaftStorage::open(&env, dir(), id).unwrap();
    s.set_hard_state(HardState {
        term: 2,
        voted_for: None,
    })
    .unwrap();
    let entries: Vec<Entry> = (1..)
        .zip(terms)
        .map(|(index, &term)| Entry {
            term,
            index,
            data: Vec::new(),
        })
        .collect();
    s.append(&entries).unwrap();
    s
}

#[test]
fn a_candidate_says_where_its_log_really_ends() {
    let m = mem(19);
    let s = storage_with(&m, 1, &[1, 1, 2]);
    let mut n = Node::new(Config::new(1, 1..=3), s, m.clone()).unwrap();
    let o = time_out(&m, &mut n);
    assert_eq!(o.messages, [ask(1, 2, 3, (2, 3)), ask(1, 3, 3, (2, 3))]);
}

#[test]
fn half_of_an_even_cluster_is_not_a_majority() {
    let m = mem(20);
    let mut n = start(&m, 1, 4);
    let _ = time_out(&m, &mut n);
    let yes = |from| msg(from, 1, 1, Body::VoteReply { granted: true });
    let _ = n.step(yes(2)).unwrap();
    assert!(matches!(n.role(), Role::Candidate { .. }));
    let _ = n.step(yes(3)).unwrap();
    assert_eq!(n.role(), &Role::Leader);
}

#[test]
fn a_candidate_that_cant_store_its_own_vote_asks_for_none() {
    let m = mem(21);
    let dying = Dying::new(&m, u64::MAX);
    let mut n = node_on(Arc::new(DyingEnv(dying.clone())), 1, 3).unwrap();
    *dying.budget.lock().unwrap() = 0;
    m.advance(300 * MS);
    assert!(n.tick().is_err());
    assert!(n.step(ask(2, 1, 1, (0, 0))).is_err());
}

#[test]
fn a_vote_refused_because_its_taken_buys_no_time() {
    let m = mem(22);
    let mut n = start(&m, 3, 3);
    let _ = n.step(ask(1, 3, 1, (0, 0))).unwrap();
    let before = n.next_deadline();
    m.advance(MS);
    assert!(!granted(&n.step(ask(2, 3, 1, (0, 0))).unwrap()));
    assert_eq!(n.next_deadline(), before);
}

#[test]
fn a_followers_slow_write_doesnt_use_up_its_timeout() {
    let nanos = (200 * MS).as_nanos() as u64;
    for m1 in [ask(1, 3, 1, (0, 0)), msg(1, 3, 1, Body::Heartbeat)] {
        let m = mem(23);
        let dying = Dying::new(&m, u64::MAX);
        let mut n = node_on(Arc::new(DyingEnv(dying.clone())), 3, 3).unwrap();
        dying.sync_nanos.store(nanos, Ordering::SeqCst);
        let _ = n.step(m1).unwrap();
        assert!(n.next_deadline() >= m.now() + 150 * MS);
    }
}

#[test]
fn a_leader_beats_on_schedule() {
    let m = mem(24);
    let mut n = leader(&m, 3);
    for _ in 0..5 {
        m.advance(49 * MS);
        assert_eq!(n.tick().unwrap(), Output::default());
        m.advance(MS);
        let beat = |to| msg(1, to, 1, Body::Heartbeat);
        assert_eq!(n.tick().unwrap().messages, [beat(2), beat(3)]);
    }
}

#[test]
fn terms_run_out_with_an_error_not_a_wrap() {
    let m = mem(25);
    let mut n = start(&m, 1, 3);
    let _ = n.step(msg(2, 1, Term::MAX - 1, Body::Heartbeat)).unwrap();
    m.advance(300 * MS);
    let err = n.tick().unwrap_err();
    assert!(err.to_string().contains("exhausted"), "{err}");
}

// ---- a cluster ----

fn rng(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

struct Sim {
    mems: BTreeMap<NodeId, Arc<MemEnv>>,
    // a stopped node is missing here
    nodes: BTreeMap<NodeId, Node>,
    // messages by the millisecond they arrive, then in order sent
    net: BTreeMap<(u64, u64), Message>,
    ms: u64,
    sent: u64,
    rng: u64,
    faults: bool,
    // links that lose everything, one way
    cut: BTreeSet<(NodeId, NodeId)>,
    // what Raft promises, checked after every call
    leaders: BTreeMap<Term, NodeId>,
    votes: BTreeMap<(NodeId, Term), NodeId>,
    broken: Option<String>,
}

impl Sim {
    fn new(n: u64, seed: u64) -> Sim {
        let mems: BTreeMap<_, _> = (1..=n).map(|id| (id, mem(seed * 100 + id))).collect();
        let nodes = mems.iter().map(|(&id, m)| (id, start(m, id, n))).collect();
        Sim {
            mems,
            nodes,
            net: BTreeMap::new(),
            ms: 0,
            sent: 0,
            rng: seed,
            faults: false,
            cut: BTreeSet::new(),
            leaders: BTreeMap::new(),
            votes: BTreeMap::new(),
            broken: None,
        }
    }

    fn chance(&mut self, one_in: u64) -> bool {
        rng(&mut self.rng).is_multiple_of(one_in)
    }

    fn faulty(&mut self, one_in: u64) -> bool {
        self.faults && self.chance(one_in)
    }

    fn vote(&mut self, voter: NodeId, term: Term, candidate: NodeId) {
        let first = *self.votes.entry((voter, term)).or_insert(candidate);
        if first != candidate {
            self.broken.get_or_insert(format!(
                "node {voter} voted for {first} and {candidate} in term {term}"
            ));
        }
    }

    fn handle(&mut self, id: NodeId, r: io::Result<Output>) {
        let out = match r {
            Ok(o) => o,
            Err(e) => {
                self.broken.get_or_insert(format!("node {id}: {e}"));
                return;
            }
        };
        let (role, term) = {
            let n = &self.nodes[&id];
            (n.role().clone(), n.term())
        };
        match role {
            Role::Candidate { .. } => self.vote(id, term, id),
            Role::Leader => {
                self.vote(id, term, id);
                let first = *self.leaders.entry(term).or_insert(id);
                if first != id {
                    self.broken
                        .get_or_insert(format!("term {term} has leaders {first} and {id}"));
                }
            }
            Role::Follower { .. } => {}
        }
        for m in out.messages {
            if m.body == (Body::VoteReply { granted: true }) {
                self.vote(id, m.term, m.to);
            }
            let copies = if self.faulty(10) {
                0
            } else if self.faulty(10) {
                2
            } else {
                1
            };
            for _ in 0..copies {
                let delay = if self.faulty(20) {
                    // now and then, later than a whole election
                    rng(&mut self.rng) % 1000
                } else if self.faults {
                    1 + rng(&mut self.rng) % 30
                } else {
                    1
                };
                self.sent += 1;
                self.net.insert((self.ms + delay, self.sent), m.clone());
            }
        }
    }

    /// One millisecond: messages first, then timers.
    fn run_ms(&mut self) {
        self.ms += 1;
        for m in self.mems.values() {
            m.advance(MS);
        }
        while let Some(e) = self.net.first_entry().filter(|e| e.key().0 <= self.ms) {
            let m = e.remove();
            if self.cut.contains(&(m.from, m.to)) {
                continue;
            }
            let to = m.to;
            if let Some(n) = self.nodes.get_mut(&to) {
                let r = n.step(m);
                self.handle(to, r);
            }
        }
        for id in self.nodes.keys().copied().collect::<Vec<_>>() {
            let r = self.nodes.get_mut(&id).unwrap().tick();
            self.handle(id, r);
        }
    }

    fn stop(&mut self, id: NodeId) {
        self.nodes.remove(&id);
        self.mems[&id].crash();
    }

    fn restart(&mut self, id: NodeId) {
        let n = start(&self.mems[&id], id, self.mems.len() as u64);
        self.nodes.insert(id, n);
    }

    /// The leader, if every running node follows it in the same term.
    fn agreed(&self) -> Option<NodeId> {
        let (&id, l) = self.nodes.iter().find(|(_, n)| n.role() == &Role::Leader)?;
        self.nodes
            .iter()
            .all(|(&i, n)| {
                n.term() == l.term()
                    && (i == id || n.role() == &Role::Follower { leader: Some(id) })
            })
            .then_some(id)
    }

    /// Runs until the cluster agrees on a leader; panics after `limit` ms.
    fn elect(&mut self, limit: u64, ctx: &str) -> NodeId {
        for _ in 0..limit {
            self.run_ms();
            self.check(ctx);
            if let Some(id) = self.agreed() {
                return id;
            }
        }
        panic!("{ctx}: no leader after {limit}ms: {:?}", self.nodes);
    }

    fn check(&self, ctx: &str) {
        if let Some(why) = &self.broken {
            panic!("{ctx}, at {}ms: {why}", self.ms);
        }
    }
}

/// On a network that loses nothing: about 7 rounds of elections.
const BOUND_MS: u64 = 2000;

#[test]
fn three_nodes_elect_one_leader_and_keep_it() {
    for seed in 0..200 {
        let ctx = format!("seed {seed}");
        let mut sim = Sim::new(3, seed);
        let id = sim.elect(BOUND_MS, &ctx);
        let term = sim.nodes[&id].term();
        for _ in 0..3000 {
            sim.run_ms();
        }
        sim.check(&ctx);
        assert_eq!(sim.agreed(), Some(id), "{ctx}");
        assert_eq!(sim.nodes[&id].term(), term, "{ctx}: a needless election");
    }
}

#[test]
fn a_dead_leader_is_replaced_and_rejoins_as_a_follower() {
    for seed in 0..200 {
        let ctx = format!("seed {seed}");
        let mut sim = Sim::new(3, seed);
        let old = sim.elect(BOUND_MS, &ctx);
        sim.stop(old);
        let new = sim.elect(BOUND_MS, &ctx);
        assert_ne!(new, old);
        sim.restart(old);
        assert_eq!(sim.elect(BOUND_MS, &ctx), new, "{ctx}");
    }
}

#[test]
fn a_minority_elects_nobody() {
    let mut sim = Sim::new(3, 1);
    sim.stop(1);
    sim.stop(2);
    for _ in 0..5000 {
        sim.run_ms();
    }
    sim.check("minority");
    assert!(sim.leaders.is_empty());
    sim.restart(1);
    sim.elect(BOUND_MS, "majority back");
}

#[test]
fn a_split_vote_resolves_within_a_few_rounds() {
    for seed in 0..200 {
        let ctx = format!("seed {seed}");
        let mut sim = Sim::new(3, seed);
        // everyone times out before anyone hears a thing
        for m in sim.mems.values() {
            m.advance(300 * MS);
        }
        for id in 1..=3 {
            let r = sim.nodes.get_mut(&id).unwrap().tick();
            sim.handle(id, r);
        }
        for _ in 0..5 {
            sim.run_ms();
        }
        assert!(sim.leaders.is_empty(), "{ctx}: the vote wasn't split");
        assert!(sim.nodes.values().all(|n| n.term() == 1), "{ctx}");
        let id = sim.elect(BOUND_MS, &ctx);
        let term = sim.nodes[&id].term();
        assert!(term <= 6, "{ctx}: took until term {term}");
    }
}

#[test]
fn only_a_node_with_the_newest_log_can_win() {
    // node 1 is missing an entry the other two have
    for seed in 0..100 {
        let ctx = format!("seed {seed}");
        let mut sim = Sim::new(3, seed);
        let logs: [(NodeId, &[Term]); 3] = [(1, &[1]), (2, &[1, 2]), (3, &[1, 2])];
        for (id, terms) in logs {
            sim.nodes.remove(&id);
            drop(storage_with(&sim.mems[&id], id, terms));
            sim.restart(id);
        }
        for _ in 0..3 {
            let id = sim.elect(BOUND_MS, &ctx);
            assert_ne!(id, 1, "{ctx}");
            sim.stop(id);
            sim.restart(id);
        }
    }
}

/// Loss, delays, duplicates, one-way cuts and power losses for 20 simulated
/// seconds. With `forget`, a node that restarts has lost its last vote, as
/// if its disk had lied about the fsync.
fn chaos(n: u64, seed: u64, forget: bool) -> Sim {
    let mut sim = Sim::new(n, seed);
    sim.faults = true;
    let state = dir().join("state");
    let blank: BTreeMap<_, _> = sim
        .mems
        .iter()
        .map(|(&id, m)| (id, m.read_all(&state).unwrap()))
        .collect();
    for _ in 0..20_000 {
        sim.run_ms();
        if sim.broken.is_some() {
            break;
        }
        if sim.chance(150) {
            let id = 1 + rng(&mut sim.rng) % n;
            if sim.nodes.contains_key(&id) {
                sim.stop(id);
                if forget {
                    sim.mems[&id].write_all(&state, &blank[&id]).unwrap();
                }
            }
        }
        if sim.chance(100) {
            let id = 1 + rng(&mut sim.rng) % n;
            if !sim.nodes.contains_key(&id) {
                sim.restart(id);
            }
        }
        if sim.chance(200) {
            let link = (1 + rng(&mut sim.rng) % n, 1 + rng(&mut sim.rng) % n);
            if !sim.cut.remove(&link) {
                sim.cut.insert(link);
            }
        }
    }
    sim
}

#[test]
fn never_two_leaders_in_a_term_whatever_the_network_and_power_do() {
    let mut elections = 0;
    for seed in 0..60 {
        let n = [3, 5][seed as usize % 2];
        let ctx = format!("{n} nodes, seed {seed}");
        let mut sim = chaos(n, seed, false);
        sim.check(&ctx);
        elections += sim.leaders.len();
        // and once the trouble stops, they agree
        sim.faults = false;
        sim.cut.clear();
        for id in 1..=n {
            if !sim.nodes.contains_key(&id) {
                sim.restart(id);
            }
        }
        sim.elect(BOUND_MS + 1000, &ctx); // messages still in flight
    }
    assert!(elections > 300, "only {elections} elections were won");
}

#[test]
fn the_checker_catches_nodes_that_forget_their_votes() {
    let caught = (0..20)
        .filter(|&seed| chaos(3, seed, true).broken.is_some())
        .count();
    assert!(caught >= 15, "only {caught} of 20 runs caught it");
}

mod qa;
