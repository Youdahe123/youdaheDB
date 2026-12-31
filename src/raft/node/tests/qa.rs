//! What the tests in the parent don't reach: nodes that die in the middle of
//! a write, clocks and disks that run at different speeds, clusters of even
//! size, and the last terms there are.
use super::*;

/// The parent's cluster, except that a node can die inside a call (of a kill
/// or a power loss), has its own clock speed, and may have a slow disk.
struct Rough {
    sim: Sim,
    disks: BTreeMap<NodeId, Arc<Dying>>,
    // percent of real time
    speed: BTreeMap<NodeId, u32>,
    deaths: u64,
}

impl Rough {
    fn new(n: u64, seed: u64, speeds: &[u32]) -> Rough {
        let mut sim = Sim::new(n, seed);
        sim.nodes.clear();
        let speed = (1..=n)
            .map(|id| (id, speeds[(seed + id) as usize % speeds.len()]))
            .collect();
        let mut r = Rough {
            sim,
            disks: BTreeMap::new(),
            speed,
            deaths: 0,
        };
        for id in 1..=n {
            r.boot(id, u64::MAX, false);
        }
        r
    }

    fn draw(&mut self, below: u64) -> u64 {
        rng(&mut self.sim.rng) % below
    }

    /// Starts `id`, to die at its `budget`-th write: maybe within `open`.
    fn boot(&mut self, id: NodeId, budget: u64, kill_only: bool) {
        let d = Dying::new(&self.sim.mems[&id], budget);
        d.kill_only.store(kill_only, Ordering::SeqCst);
        let n = self.sim.mems.len() as u64;
        match node_on(Arc::new(DyingEnv(d.clone())), id, n) {
            Ok(node) => {
                self.sim.nodes.insert(id, node);
                self.disks.insert(id, d);
                self.sim.look_at_log(id, true);
            }
            Err(e) => {
                assert!(d.dead.load(Ordering::SeqCst), "node {id} won't start: {e}");
                self.deaths += 1;
            }
        }
    }

    fn call(&mut self, id: NodeId, f: impl FnOnce(&mut Node) -> io::Result<Output>) {
        let Some(node) = self.sim.nodes.get_mut(&id) else {
            return;
        };
        let r = f(node);
        if r.is_err() && self.disks[&id].dead.load(Ordering::SeqCst) {
            self.sim.nodes.remove(&id);
            self.deaths += 1;
        } else {
            self.sim.handle(id, r);
        }
    }

    fn run_ms(&mut self) {
        self.sim.ms += 1;
        for (id, m) in &self.sim.mems {
            m.advance(MS * self.speed[id] / 100);
        }
        while let Some(e) = self
            .sim
            .net
            .first_entry()
            .filter(|e| e.key().0 <= self.sim.ms)
        {
            let m = e.remove();
            if !self.sim.cut.contains(&(m.from, m.to)) {
                self.call(m.to, |n| n.step(m));
            }
        }
        for id in 1..=self.sim.mems.len() as u64 {
            self.call(id, Node::tick);
        }
        for (id, data) in self.sim.new_writes() {
            self.call(id, |n| write(n, data));
        }
    }

    fn trouble(&mut self) {
        let n = self.sim.mems.len() as u64;
        let id = 1 + self.draw(n);
        match self.draw(1000) {
            // the plug, or the process, goes a few writes from now
            0..=2 => {
                if let Some(d) = self.disks.get(&id) {
                    let (budget, kill) = (self.sim.rng % 8, self.sim.rng % 16 < 8);
                    d.kill_only.store(kill, Ordering::SeqCst);
                    *d.budget.lock().unwrap() = budget;
                }
            }
            // the process goes now: a leader at rest writes nothing, so a
            // budget alone would never end it
            3 | 4 => {
                self.deaths += self.sim.nodes.remove(&id).is_some() as u64;
            }
            // the power goes, whether or not the process still ran
            5 => {
                self.deaths += self.sim.nodes.remove(&id).is_some() as u64;
                self.sim.mems[&id].crash();
            }
            6..=40 if !self.sim.nodes.contains_key(&id) => {
                let budget = [3, 9, u64::MAX][self.draw(3) as usize];
                let kill = self.draw(2) == 0;
                self.boot(id, budget, kill);
            }
            41 | 42 => {
                let link = (id, 1 + self.draw(n));
                if self.sim.cut.len() < 2 {
                    self.sim.cut.insert(link);
                } else {
                    self.sim.cut.clear();
                }
            }
            43 => {
                let sync = MS * self.draw(60) as u32;
                if let Some(d) = self.disks.get(&id) {
                    d.sync_nanos.store(sync.as_nanos() as u64, Ordering::SeqCst);
                }
            }
            _ => {}
        }
    }

    fn calm(&mut self) {
        self.sim.faults = false;
        self.sim.cut.clear();
        for id in 1..=self.sim.mems.len() as u64 {
            match self.sim.nodes.get(&id) {
                Some(_) => {
                    *self.disks[&id].budget.lock().unwrap() = u64::MAX;
                    self.disks[&id].sync_nanos.store(0, Ordering::SeqCst);
                }
                None => self.boot(id, u64::MAX, false),
            }
        }
    }

    fn elect(&mut self, limit: u64, ctx: &str) -> NodeId {
        for _ in 0..limit {
            self.run_ms();
            self.sim.check(ctx);
            if let Some(id) = self.sim.agreed() {
                return id;
            }
        }
        panic!("{ctx}: no leader after {limit}ms: {:?}", self.sim.nodes);
    }
}

fn rough_run(n: u64, seed: u64, ms: u64) -> (usize, u64) {
    let ctx = format!("{n} nodes, seed {seed}");
    let mut r = Rough::new(n, seed, &[100, 90, 110, 100, 50, 200]);
    r.sim.faults = true;
    r.sim.writes = Some(60);
    for _ in 0..ms {
        r.run_ms();
        r.sim.check(&ctx);
        r.trouble();
    }
    r.calm();
    // a clock 3x too fast can always outrun the heartbeats, so agreement
    // is only owed once the clocks are close
    r.speed.values_mut().for_each(|s| *s = 100);
    r.elect(BOUND_MS + 1000, &ctx);
    for _ in 0..3000 {
        if r.sim.converged() {
            break;
        }
        r.run_ms();
        r.sim.check(&ctx);
    }
    assert!(r.sim.converged(), "{ctx}: {:?}", r.sim.nodes);
    (r.sim.leaders.len(), r.deaths)
}

#[test]
fn qa_deaths_inside_writes_and_uneven_clocks_never_make_two_leaders() {
    let long = std::env::var("RAFT_QA_SEEDS").ok();
    let seeds = long.map_or(60, |s| s.parse().unwrap());
    let (mut won, mut deaths) = (0, 0);
    for seed in 0..seeds {
        let (w, d) = rough_run([3, 2, 5, 4, 3, 1][seed as usize % 6], seed, 10_000);
        won += w as u64;
        deaths += d;
    }
    assert!(won > 3 * seeds && deaths > 5 * seeds, "{won} won, {deaths}");
}

#[test]
fn qa_clocks_ten_percent_apart_keep_one_leader() {
    for seed in 0..30 {
        let ctx = format!("seed {seed}");
        let mut r = Rough::new(3, seed, &[90, 100, 110]);
        let id = r.elect(BOUND_MS, &ctx);
        let won = r.sim.leaders.len();
        for _ in 0..3000 {
            r.run_ms();
        }
        assert_eq!(r.sim.agreed(), Some(id), "{ctx}");
        assert_eq!(r.sim.leaders.len(), won, "{ctx}: a needless election");
    }
}

#[test]
fn qa_half_of_an_even_cluster_is_not_a_majority() {
    let m = mem(40);
    let mut n = start(&m, 1, 4);
    let _ = time_out(&m, &mut n);
    let yes = |from| msg(from, 1, 1, Body::VoteReply { granted: true });
    let _ = n.step(yes(2)).unwrap();
    assert!(matches!(n.role(), Role::Candidate { .. }), "2 votes of 4");
    let _ = n.step(yes(3)).unwrap();
    assert_eq!(n.role(), &Role::Leader);

    let mut sim = Sim::new(4, 7);
    for a in [1, 2] {
        for b in [3, 4] {
            sim.cut.extend([(a, b), (b, a)]);
        }
    }
    for _ in 0..5000 {
        sim.run_ms();
    }
    sim.check("2 + 2");
    assert!(sim.leaders.is_empty(), "half a cluster elected a leader");
    sim.cut.clear();
    sim.elect(BOUND_MS, "healed");
}

#[test]
fn qa_two_nodes_elect_only_together() {
    for seed in 0..20 {
        let mut sim = Sim::new(2, seed);
        let id = sim.elect(BOUND_MS, "two");
        sim.stop(3 - id);
        let won = sim.leaders.len();
        sim.stop(id);
        sim.restart(id);
        for _ in 0..2000 {
            sim.run_ms();
        }
        sim.check("one of two");
        assert_eq!(sim.leaders.len(), won, "one node of two elected itself");
        sim.restart(3 - id);
        sim.elect(BOUND_MS, "both back");
    }
}

fn at_term(m: &Arc<MemEnv>, term: Term) -> Node {
    let env: EnvRef = m.clone();
    let mut s = RaftStorage::open(&env, dir(), 1).unwrap();
    let voted_for = None;
    s.set_hard_state(HardState { term, voted_for }).unwrap();
    Node::new(Config::new(1, 1..=3), s, env).unwrap()
}

#[test]
fn qa_the_last_terms_neither_wrap_nor_panic() {
    let m = mem(43);
    let mut n = at_term(&m, Term::MAX - 2);
    let o = time_out(&m, &mut n);
    assert_eq!((n.term(), o.messages.len()), (Term::MAX - 1, 2));
    // no term is left for another election: an error, not a wrap to 0
    m.advance(1000 * MS);
    assert!(n.tick().is_err());
    assert_eq!(n.term(), Term::MAX - 1);
    drop(n);
    // it can still vote-check and follow a leader in the last term
    let mut n = start(&m, 1, 3);
    assert!(!granted(&n.step(ask(2, 1, Term::MAX - 1, (0, 0))).unwrap()));
    let _ = n.step(msg(2, 1, Term::MAX - 1, beat(1))).unwrap();
    assert_eq!(n.role(), &Role::Follower { leader: Some(2) });
}

/// Killed (not a power loss) at any write while granting a vote, asked again
/// by the same candidate, then the power goes at any write: if either life
/// said yes, no other candidate may get that vote.
#[test]
fn qa_a_vote_repeated_after_a_kill_survives_a_later_power_loss() {
    let mut told = 0;
    for first in 0..30 {
        for second in 0..30 {
            let m = mem(44);
            drop(start(&m, 3, 3));
            let mut yes = false;
            for (budget, kill) in [(first, true), (second, false)] {
                let d = Dying::new(&m, budget);
                d.kill_only.store(kill, Ordering::SeqCst);
                let r = node_on(Arc::new(DyingEnv(d)), 3, 3)
                    .and_then(|mut n| n.step(ask(1, 3, 1, (0, 0))));
                yes |= r.is_ok_and(|o| granted(&o));
            }
            m.crash();
            let mut n = start(&m, 3, 3);
            let other = granted(&n.step(ask(2, 3, 1, (0, 0))).unwrap());
            assert!(!(yes && other), "{first}, {second}: voted twice");
            told += yes as u32;
        }
    }
    assert!(told > 100, "{told}");
}

#[test]
fn qa_a_slow_disk_doesnt_use_up_a_voters_timeout() {
    let m = mem(45);
    let d = Dying::new(&m, u64::MAX);
    let mut n = node_on(Arc::new(DyingEnv(d.clone())), 3, 3).unwrap();
    let nanos = (200 * MS).as_nanos() as u64;
    d.sync_nanos.store(nanos, Ordering::SeqCst);
    assert!(granted(&n.step(ask(1, 3, 1, (0, 0))).unwrap()));
    assert!(m.now() >= 400 * MS, "the disk wasn't slow");
    assert!(n.next_deadline() >= m.now() + 150 * MS);
}

#[test]
fn qa_an_election_that_cant_be_stored_never_happened() {
    let m = mem(46);
    let d = Dying::new(&m, u64::MAX);
    let mut n = node_on(Arc::new(DyingEnv(d.clone())), 1, 3).unwrap();
    *d.budget.lock().unwrap() = 0;
    m.advance(300 * MS);
    assert!(n.tick().is_err());
    assert_eq!(n.role(), &Role::Follower { leader: None });
    assert_eq!(n.term(), 0);
}

/// The rules, written a second time and as plainly as possible, for one node
/// with an empty log. Restarts keep `term` and `vote` and nothing else.
#[derive(Default)]
struct Rules {
    term: Term,
    vote: Option<NodeId>,
    leading: bool,
    // who voted for us, while we are a candidate
    votes: Option<BTreeSet<NodeId>>,
    leader: Option<NodeId>,
}

impl Rules {
    fn restart(&mut self) {
        (self.leading, self.votes, self.leader) = (false, None, None);
    }

    /// The reply it owes, or None if this message must stop the node.
    fn step(&mut self, m: &Message, n: u64) -> Option<Option<Body>> {
        let known = m.to == 1 && (2..=n).contains(&m.from) && m.term != Term::MAX;
        if !known {
            return Some(None);
        }
        if m.term > self.term {
            (self.term, self.vote) = (m.term, None);
            self.restart();
        }
        let current = m.term == self.term;
        match m.body {
            Body::RequestVote { .. } => {
                let granted = current && self.vote.is_none_or(|v| v == m.from);
                if granted {
                    self.vote = Some(m.from);
                }
                Some(Some(Body::VoteReply { granted }))
            }
            Body::Append { seq, .. } => {
                let mut result = AppendResult::StaleTerm;
                if current {
                    result = AppendResult::Matched(0);
                    if self.leading || self.leader.is_some_and(|l| l != m.from) {
                        return None;
                    }
                    self.votes = None;
                    self.leader = Some(m.from);
                }
                Some(Some(append_reply(seq, 0, result)))
            }
            Body::VoteReply { granted: true } if current => {
                if let Some(v) = &mut self.votes {
                    v.insert(m.from);
                    if 2 * v.len() as u64 > n {
                        (self.leading, self.votes) = (true, None);
                    }
                }
                Some(None)
            }
            _ => Some(None),
        }
    }

    fn role(&self) -> Role {
        match &self.votes {
            _ if self.leading => Role::Leader,
            Some(votes) => Role::Candidate {
                votes: votes.clone(),
            },
            None => Role::Follower {
                leader: self.leader,
            },
        }
    }
}

/// Stale, repeated and impossible messages from voters and strangers, in any
/// order, with power losses in between: after each one the node is exactly
/// where the rules say, and so is its disk.
#[test]
fn qa_any_messages_in_any_order_leave_the_node_where_the_rules_say() {
    let (mut won, mut stopped, mut granted_after_restart) = (0, 0, 0);
    for seed in 0..300 {
        let n = 1 + seed % 5;
        let m = mem(seed);
        let mut r = seed;
        let mut node = start(&m, 1, n);
        let mut rules = Rules::default();
        let mut restarted = false;
        for i in 0..200 {
            let ctx = format!("seed {seed}, {n} nodes, message {i}");
            let mut draw = |below: u64| rng(&mut r) % below;
            match draw(20) {
                0 => {
                    drop(node);
                    m.crash();
                    node = start(&m, 1, n);
                    rules.restart();
                    restarted = true;
                }
                1 | 2 if !rules.leading => {
                    let o = time_out(&m, &mut node);
                    rules.restart();
                    rules.term += 1;
                    rules.vote = Some(1);
                    rules.leading = n == 1;
                    rules.votes = (n > 1).then(|| BTreeSet::from([1]));
                    assert_eq!(o.messages.len() as u64, n - 1, "{ctx}");
                    restarted = false;
                }
                _ => {
                    let term = match draw(12) {
                        0 => Term::MAX,
                        1 | 2 => rules.term.saturating_sub(1),
                        3 => rules.term + 1,
                        _ => rules.term,
                    };
                    let body = match draw(6) {
                        0 | 1 => Body::VoteReply { granted: true },
                        2 => Body::VoteReply { granted: false },
                        3 => beat(1 + draw(5)),
                        4 => matched(1, 0),
                        _ => Body::RequestVote {
                            last_index: 0,
                            last_term: 0,
                        },
                    };
                    // 0 and n + 1 are strangers, 1 is the node itself
                    let to = 1 + (draw(10) == 0) as u64;
                    let message = msg(draw(n + 2), to, term, body);
                    let got = node.step(message.clone());
                    let Some(want) = rules.step(&message, n) else {
                        assert!(got.is_err(), "{ctx}: {message:?}");
                        stopped += 1;
                        drop(node);
                        node = start(&m, 1, n);
                        rules.restart();
                        continue;
                    };
                    let mut got = got.unwrap_or_else(|e| panic!("{ctx}: {message:?}: {e}"));
                    if rules.leading && want.is_none() && !got.messages.is_empty() {
                        // just won: it says so at once
                        assert_eq!(got.messages.len() as u64, n - 1, "{ctx}");
                        assert!(got.messages.iter().all(is_beat));
                        got.messages.clear();
                        won += 1;
                    }
                    let want = want.map(|b| msg(1, message.from, rules.term, b));
                    assert_eq!(got.messages, Vec::from_iter(want), "{ctx}: {message:?}");
                    let yes = Body::VoteReply { granted: true };
                    let voted = got.messages.iter().any(|m| m.body == yes);
                    granted_after_restart += (voted && restarted) as u32;
                }
            }
            assert_eq!(node.role(), &rules.role(), "{ctx}");
            let disk = node.storage.hard_state();
            assert_eq!(
                (disk.term, disk.voted_for),
                (rules.term, rules.vote),
                "{ctx}"
            );
        }
    }
    assert!(won > 100, "{won}");
    assert!(stopped > 100, "{stopped}");
    assert!(granted_after_restart > 100, "{granted_after_restart}");
}
