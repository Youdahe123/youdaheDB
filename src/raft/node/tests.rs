//! Elections and replication, one rule at a time and then a whole simulated cluster: every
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

/// A heartbeat from a leader with an empty log.
fn beat(seq: u64) -> Body {
    append(seq, (0, 0), &[])
}

/// Entries of these terms, after an entry `prev` (index, term).
fn append(seq: u64, prev: (Index, Term), terms: &[Term]) -> Body {
    Body::Append {
        seq,
        prev_index: prev.0,
        prev_term: prev.1,
        entries: entries(prev.0 + 1, terms),
    }
}

fn entries(first: Index, terms: &[Term]) -> Vec<Entry> {
    let entry = |(index, &term)| Entry {
        term,
        index,
        data: Vec::new(),
    };
    (first..).zip(terms).map(entry).collect()
}

fn append_reply(seq: u64, prev_index: Index, result: AppendResult) -> Body {
    Body::AppendReply {
        seq,
        prev_index,
        result,
    }
}

/// The good answer to a heartbeat.
fn matched(seq: u64, prev_index: Index) -> Body {
    append_reply(seq, prev_index, AppendResult::Matched(prev_index))
}

fn is_beat(m: &Message) -> bool {
    matches!(&m.body, Body::Append { entries, .. } if entries.is_empty())
}

fn log_of(n: &Node) -> Vec<Entry> {
    let s = n.storage();
    if s.last_index() < s.first_index() {
        return Vec::new();
    }
    s.entries(s.first_index(), s.last_index() + 1, usize::MAX)
        .unwrap()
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
    assert!(o.messages.iter().all(is_beat));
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
        beat(1),
        matched(1, 0),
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
    let _ = n.step(msg(2, 1, 5, beat(1))).unwrap();
    let o = n.step(msg(3, 1, 4, beat(1))).unwrap();
    assert_eq!(
        o.messages,
        [msg(1, 3, 5, append_reply(1, 0, AppendResult::StaleTerm))]
    );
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
    let _ = n.step(msg(2, 1, 1, beat(1))).unwrap();
    assert_eq!(n.role(), &Role::Follower { leader: Some(2) });
}

#[test]
fn two_leaders_in_one_term_stop_the_node() {
    let m = mem(13);
    let mut n = leader(&m, 3);
    let err = n.step(msg(3, 1, 1, beat(1))).unwrap_err();
    assert!(err.to_string().contains("two raft leaders"), "{err}");
    m.advance(1000 * MS);
    assert!(n.tick().is_err(), "a stopped node must send nothing");

    let mut f = start(&mem(14), 1, 3);
    let _ = f.step(msg(2, 1, 1, beat(1))).unwrap();
    assert!(f.step(msg(3, 1, 1, beat(1))).is_err());
}

#[test]
fn strangers_and_the_last_term_are_ignored() {
    let mut n = start(&mem(15), 1, 3);
    for m in [
        msg(9, 1, 50, beat(1)),
        msg(1, 1, 50, beat(1)),
        msg(2, 3, 50, beat(1)),
        msg(2, 1, Term::MAX, beat(1)),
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

/// Storage in term 2, or the last of `terms`, whose log holds entries of
/// these terms.
fn storage_with(m: &Arc<MemEnv>, id: NodeId, terms: &[Term]) -> RaftStorage {
    let env: EnvRef = m.clone();
    let mut s = RaftStorage::open(&env, dir(), id).unwrap();
    s.set_hard_state(HardState {
        term: terms.last().map_or(2, |&t| t.max(2)),
        voted_for: None,
    })
    .unwrap();
    s.append(&entries(1, terms)).unwrap();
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
    for m1 in [ask(1, 3, 1, (0, 0)), msg(1, 3, 1, beat(1))] {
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
        let o = n.tick().unwrap().messages;
        assert!(o.iter().all(is_beat));
        assert_eq!(o.iter().map(|m| m.to).collect::<Vec<_>>(), [2, 3]);
    }
}

#[test]
fn terms_run_out_with_an_error_not_a_wrap() {
    let m = mem(25);
    let mut n = start(&m, 1, 3);
    let _ = n.step(msg(2, 1, Term::MAX - 1, beat(1))).unwrap();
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
    // one in this many milliseconds, a leader is given a few writes
    writes: Option<u64>,
    // how long a message takes when nothing is wrong
    delay: u64,
    // the bug of a follower that doesn't compare the entry before the new ones
    skip_check: bool,
    // every node's log, as of its last call, and the terms they lead
    logs: BTreeMap<NodeId, Vec<Entry>>,
    leading: BTreeMap<NodeId, Term>,
    // each entry there ever was, by index and term: its data, and the term
    // of the entry before it. Equal here means equal all the way down.
    entries: BTreeMap<(Index, Term), (Term, Vec<u8>)>,
    // the most each node said it has, and in which term
    acked: BTreeMap<NodeId, (Term, Index)>,
    // appends with entries sent, by link
    batches: BTreeMap<(NodeId, NodeId), u64>,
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
            writes: None,
            delay: 1,
            skip_check: false,
            logs: BTreeMap::new(),
            leading: BTreeMap::new(),
            entries: BTreeMap::new(),
            acked: BTreeMap::new(),
            batches: BTreeMap::new(),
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
        self.look_at_log(id, false);
        for m in out.messages {
            match &m.body {
                Body::AppendReply {
                    result: AppendResult::Matched(i),
                    ..
                } => {
                    let a = self.acked.entry(id).or_default();
                    *a = (*a).max((m.term, *i));
                }
                Body::Append { .. } if !is_beat(&m) => {
                    *self.batches.entry((m.from, m.to)).or_default() += 1;
                }
                _ => {}
            }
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
                    self.delay
                };
                self.sent += 1;
                self.net.insert((self.ms + delay, self.sent), m.clone());
            }
        }
    }

    /// Checks what replication promises about `id`'s log. `restarted` says
    /// that it came back from its disk, and may have lost what it never
    /// acknowledged.
    fn look_at_log(&mut self, id: NodeId, restarted: bool) {
        let n = &self.nodes[&id];
        let (term, leads) = (n.term(), n.role() == &Role::Leader);
        let old = self.logs.entry(id).or_default();
        let end = |l: &[Entry]| l.last().map_or((0, 0), |e| (e.index, e.term));
        let mut broken = None;
        if restarted || end(old) != (n.storage.last_index(), n.storage.last_term()) {
            let new = log_of(n);
            if !restarted && leads && self.leading.get(&id) == Some(&term) && !new.starts_with(old)
            {
                broken = Some(format!("leader {id} changed its own log in term {term}"));
            }
            if restarted {
                // in one term only one leader writes, so what a node said it
                // has in this term must still be there
                let (t, i) = self.acked.get(&id).copied().unwrap_or_default();
                let i = i as usize;
                if t == term && (new.len() < i || new[..i] != old[..i]) {
                    broken = Some(format!("node {id} lost entries it acknowledged, up to {i}"));
                }
            }
            let mut before = 0;
            for e in &new {
                let this = (before, e.data.clone());
                before = e.term;
                let first = self.entries.entry((e.index, e.term));
                if *first.or_insert_with(|| this.clone()) != this {
                    broken = Some(format!("node {id} has a different {e:?}"));
                }
            }
            *old = new;
        }
        if leads {
            self.leading.insert(id, term);
            for (peer, p) in &n.peers {
                let theirs = self.nodes.get(peer).filter(|o| o.term() == term);
                if theirs
                    .is_some_and(|o| o.storage.term_at(p.matched) != n.storage.term_at(p.matched))
                {
                    let i = p.matched;
                    broken = Some(format!("leader {id} thinks {peer} has entry {i}"));
                }
            }
        } else {
            self.leading.remove(&id);
        }
        if let Some(why) = broken {
            self.broken.get_or_insert(why);
        }
    }

    /// The nodes that should get writes now, and what.
    fn new_writes(&mut self) -> Vec<(NodeId, Vec<Vec<u8>>)> {
        let Some(one_in) = self.writes else {
            return Vec::new();
        };
        let leads = |(&id, n): (&NodeId, &Node)| (n.role() == &Role::Leader).then_some(id);
        let leaders: Vec<NodeId> = self.nodes.iter().filter_map(leads).collect();
        let mut out = Vec::new();
        for id in leaders {
            if self.chance(one_in) {
                let n = 1 + rng(&mut self.rng) % 3;
                let data = (0..n).map(|_| rng(&mut self.rng).to_le_bytes().to_vec());
                out.push((id, data.collect()));
            }
        }
        out
    }

    /// One millisecond: messages first, then timers, then writes.
    fn run_ms(&mut self) {
        self.ms += 1;
        for m in self.mems.values() {
            m.advance(MS);
        }
        while let Some(e) = self.net.first_entry().filter(|e| e.key().0 <= self.ms) {
            let mut m = e.remove();
            if self.cut.contains(&(m.from, m.to)) {
                continue;
            }
            let to = m.to;
            if let Some(n) = self.nodes.get_mut(&to) {
                if let Body::Append {
                    prev_index,
                    prev_term,
                    ..
                } = &mut m.body
                {
                    if self.skip_check {
                        *prev_term = n.storage.term_at(*prev_index).unwrap_or(*prev_term);
                    }
                }
                let r = n.step(m);
                self.handle(to, r);
            }
        }
        for id in self.nodes.keys().copied().collect::<Vec<_>>() {
            let r = self.nodes.get_mut(&id).unwrap().tick();
            self.handle(id, r);
        }
        for (id, data) in self.new_writes() {
            let r = write(self.nodes.get_mut(&id).unwrap(), data);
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
        self.look_at_log(id, true);
    }

    /// Whether every node runs and has the leader's log, up to an entry of
    /// its own term.
    fn converged(&self) -> bool {
        let Some(id) = self.agreed() else {
            return false;
        };
        let log = &self.logs[&id];
        self.nodes.len() == self.mems.len()
            && log.last().is_some_and(|e| e.term == self.nodes[&id].term())
            && self.logs.values().all(|l| l == log)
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

/// `propose`, if it still leads.
fn write(n: &mut Node, data: Vec<Vec<u8>>) -> io::Result<Output> {
    match n.propose(data) {
        Ok((_, o)) => Ok(o),
        Err(ProposeError::Stopped(e)) => Err(e),
        Err(ProposeError::NotLeader { .. }) => Ok(Output::default()),
        Err(e) => panic!("{e}"),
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
    for seed in 0..300 {
        let ctx = format!("seed {seed}");
        let mut sim = Sim::new(3, seed);
        let logs: [(NodeId, &[Term]); 3] = [(1, &[1]), (2, &[1, 2]), (3, &[1, 2])];
        for (id, terms) in logs {
            sim.nodes.remove(&id);
            drop(storage_with(&sim.mems[&id], id, terms));
            sim.restart(id);
        }
        // only the first time: that leader sends node 1 what it is missing
        assert_ne!(sim.elect(BOUND_MS, &ctx), 1, "{ctx}");
        for _ in 0..10 {
            sim.run_ms();
        }
        sim.check(&ctx);
        assert_eq!(sim.logs[&1], sim.logs[&2], "{ctx}");
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Bug {
    None,
    /// A node that restarts has lost its last vote, as if its disk had lied
    /// about the fsync.
    ForgetsVotes,
    /// The same for its last entry: what acknowledging before the fsync does.
    ForgetsEntries,
    /// A follower takes entries whatever is before them.
    SkipsCheck,
}

/// Writes, loss, delays, duplicates, one-way cuts and power losses for 20
/// simulated seconds.
fn chaos(n: u64, seed: u64, bug: Bug) -> Sim {
    let mut sim = Sim::new(n, seed);
    sim.faults = true;
    sim.writes = Some(20);
    sim.skip_check = bug == Bug::SkipsCheck;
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
                match bug {
                    Bug::ForgetsVotes => {
                        // the log can't outrun the term, so it goes too
                        let env: EnvRef = sim.mems[&id].clone();
                        for p in env.read_dir(dir()).unwrap() {
                            if p.extension().is_some_and(|e| e == "seg") {
                                env.remove_file(&p).unwrap();
                            }
                        }
                        sim.mems[&id].write_all(&state, &blank[&id]).unwrap();
                        sim.acked.remove(&id);
                    }
                    Bug::ForgetsEntries => {
                        let env: EnvRef = sim.mems[&id].clone();
                        let mut s = RaftStorage::open(&env, dir(), id).unwrap();
                        if s.last_index() > 0 {
                            s.truncate_from(s.last_index()).unwrap();
                        }
                    }
                    Bug::None | Bug::SkipsCheck => {}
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
fn whatever_the_network_and_power_do_there_is_one_leader_and_one_log() {
    let (mut elections, mut entries) = (0, 0);
    for seed in 0..60 {
        let n = [3, 5][seed as usize % 2];
        let ctx = format!("{n} nodes, seed {seed}");
        let mut sim = chaos(n, seed, Bug::None);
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
        for _ in 0..3000 {
            if sim.converged() {
                break;
            }
            sim.run_ms();
            sim.check(&ctx);
        }
        assert!(sim.converged(), "{ctx}: {:?}", sim.nodes);
        entries += sim.entries.len();
    }
    assert!(elections > 300, "only {elections} elections were won");
    assert!(entries > 5000, "only {entries} entries were written");
}

#[test]
fn the_checker_catches_nodes_that_forget_their_votes() {
    let caught = (0..20)
        .filter(|&seed| chaos(3, seed, Bug::ForgetsVotes).broken.is_some())
        .count();
    assert!(caught >= 15, "only {caught} of 20 runs caught it");
}

mod qa;
mod replication;
