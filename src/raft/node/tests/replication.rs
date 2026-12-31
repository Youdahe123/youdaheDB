//! Log replication (#25): the rules one at a time, the logs of the Raft
//! paper's figure 7, and clusters that are slow, far apart or far behind.
use super::*;

/// The entries' terms.
fn terms(n: &Node) -> Vec<Term> {
    log_of(n).iter().map(|e| e.term).collect()
}

fn node_with(m: &Arc<MemEnv>, id: NodeId, n: u64, terms: &[Term]) -> Node {
    let s = storage_with(m, id, terms);
    Node::new(Config::new(id, 1..=n), s, m.clone()).unwrap()
}

/// Node 1 of 3 with this log, just elected in `term`, and what it sent.
fn leader_with(m: &Arc<MemEnv>, log: &[Term], term: Term) -> (Node, Vec<Message>) {
    let mut n = node_with(m, 1, 3, log);
    let _ = n
        .step(msg(3, 1, term - 1, Body::VoteReply { granted: false }))
        .unwrap();
    let _ = time_out(m, &mut n);
    let o = n
        .step(msg(3, 1, term, Body::VoteReply { granted: true }))
        .unwrap();
    assert_eq!((n.role(), n.term()), (&Role::Leader, term));
    (n, o.messages)
}

/// Delivers everything between nodes 1 and 2 until both are quiet. Returns
/// how many appends that took.
fn pump(a: &mut Node, b: &mut Node, mut waiting: Vec<Message>) -> u32 {
    let mut appends = 0;
    while let Some(m) = waiting.pop() {
        appends += matches!(m.body, Body::Append { .. }) as u32;
        assert!(appends < 1000, "they never agree");
        let to = match m.to {
            1 => &mut *a,
            2 => &mut *b,
            _ => continue,
        };
        waiting.extend(to.step(m).unwrap().messages);
    }
    appends
}

fn result(o: &Output) -> AppendResult {
    match o.messages[..] {
        [Message {
            body: Body::AppendReply { result, .. },
            ..
        }] => result,
        ref m => panic!("not one append reply: {m:?}"),
    }
}

fn some(n: usize) -> Vec<Vec<u8>> {
    vec![b"x".to_vec(); n]
}

// ---- a follower ----

#[test]
fn a_follower_takes_entries_only_behind_one_it_shares() {
    use AppendResult::*;
    // (what is sent, the answer, the log after)
    type Case = (Body, AppendResult, &'static [Term]);
    let cases: [Case; 9] = [
        // the log is 1 1 2 2 2 and the leader's term 5
        (
            append(1, (5, 2), &[5, 5]),
            Matched(7),
            &[1, 1, 2, 2, 2, 5, 5],
        ),
        (append(1, (5, 2), &[]), Matched(5), &[1, 1, 2, 2, 2]),
        // too short
        (
            append(1, (9, 5), &[5]),
            Rejected { hint: 5 },
            &[1, 1, 2, 2, 2],
        ),
        // another term there: skip all of it
        (
            append(1, (5, 3), &[5]),
            Rejected { hint: 2 },
            &[1, 1, 2, 2, 2],
        ),
        (
            append(1, (2, 2), &[5]),
            Rejected { hint: 0 },
            &[1, 1, 2, 2, 2],
        ),
        // a conflict: that entry and all after it go
        (append(1, (2, 1), &[3]), Matched(3), &[1, 1, 3]),
        (append(1, (0, 0), &[4, 4]), Matched(2), &[4, 4]),
        // a late message about entries we have removes nothing, and says
        // nothing about the rest
        (append(1, (1, 1), &[1, 2]), Matched(3), &[1, 1, 2, 2, 2]),
        (append(1, (0, 0), &[]), Matched(0), &[1, 1, 2, 2, 2]),
    ];
    for (body, want, after) in cases {
        let m = mem(60);
        let mut n = node_with(&m, 2, 3, &[1, 1, 2, 2, 2]);
        let o = n.step(msg(1, 2, 5, body.clone())).unwrap();
        assert_eq!(result(&o), want, "{body:?}");
        assert_eq!(terms(&n), after, "{body:?}");
        // whatever the answer, the leader is alive
        assert_eq!(n.role(), &Role::Follower { leader: Some(1) });
        // and what was said survives the power going
        drop(n);
        m.crash();
        assert_eq!(terms(&start(&m, 2, 3)), after, "{body:?}");
    }
}

#[test]
fn a_rejection_gives_the_leader_time_too() {
    let m = mem(61);
    let mut n = start(&m, 2, 3);
    for _ in 0..20 {
        m.advance(100 * MS);
        let o = n.step(msg(1, 2, 5, append(1, (9, 5), &[]))).unwrap();
        assert_eq!(result(&o), AppendResult::Rejected { hint: 0 });
        assert!(n.next_deadline() >= m.now() + 150 * MS);
    }
}

#[test]
fn malformed_appends_are_dropped_with_their_term() {
    let m = mem(62);
    let mut n = node_with(&m, 2, 3, &[1, 1]);
    let raw = |prev_index, prev_term, entries| Body::Append {
        seq: 1,
        prev_index,
        prev_term,
        entries,
    };
    let mut gap = entries(3, &[1, 1]);
    gap[1].index = 5;
    let mut huge = entries(3, &[1]);
    huge[0].data = vec![0; MAX_FRAME_BODY];
    let bad = [
        raw(2, 1, gap),
        raw(2, 1, entries(4, &[1])),
        raw(2, 1, entries(3, &[3, 2])),
        raw(2, 4, entries(3, &[3])),
        raw(2, 1, entries(3, &[10])),
        raw(2, 10, Vec::new()),
        raw(0, 1, Vec::new()),
        raw(Index::MAX, 1, entries(1, &[1])),
        raw(2, 1, huge),
    ];
    for (i, body) in (1..).zip(bad) {
        let o = n.step(msg(1, 2, 9, body)).unwrap();
        assert_eq!(o, Output::default(), "case {i}");
        assert_eq!((n.malformed(), n.term()), (i, 2), "case {i}");
    }
    assert_eq!(terms(&n), [1, 1]);
    // it still works
    let o = n.step(msg(1, 2, 9, append(1, (2, 1), &[9]))).unwrap();
    assert_eq!(result(&o), AppendResult::Matched(3));
}

#[test]
fn a_crash_at_any_write_never_takes_back_an_entry() {
    let (mut told, mut died) = (0, 0);
    for budget in 0..60 {
        let m = mem(63);
        drop(storage_with(&m, 2, &[1, 1, 2, 2]));
        let d = Dying::new(&m, budget);
        // cuts a tail as well as adding to the log
        let r = node_on(Arc::new(DyingEnv(d)), 2, 3)
            .and_then(|mut n| n.step(msg(1, 2, 5, append(1, (2, 1), &[4, 5]))));
        m.crash();
        let log = terms(&start(&m, 2, 3));
        match r {
            Ok(o) => {
                assert_eq!(result(&o), AppendResult::Matched(4));
                assert_eq!(log, [1, 1, 4, 5], "budget {budget}");
                told += 1;
            }
            Err(_) => {
                assert_eq!(log[..2], [1, 1], "budget {budget}");
                died += 1;
            }
        }
    }
    assert!(told > 0 && died > 0, "{told} told, {died} died");
}

// ---- a leader ----

#[test]
fn figure_7_every_follower_ends_with_the_leaders_log() {
    let ours = [1, 1, 1, 4, 4, 5, 5, 6, 6, 6];
    let theirs: [&[Term]; 6] = [
        &[1, 1, 1, 4, 4, 5, 5, 6, 6],          // a
        &[1, 1, 1, 4],                         // b
        &[1, 1, 1, 4, 4, 5, 5, 6, 6, 6, 6],    // c
        &[1, 1, 1, 4, 4, 5, 5, 6, 6, 6, 7, 7], // d
        &[1, 1, 1, 4, 4, 4, 4],                // e
        &[1, 1, 1, 2, 2, 2, 3, 3, 3, 3, 3],    // f
    ];
    for (name, theirs) in ('a'..).zip(theirs) {
        let (ma, mb) = (mem(64), mem(65));
        let (mut a, first) = leader_with(&ma, &ours, 8);
        let mut b = node_with(&mb, 2, 3, theirs);
        pump(&mut a, &mut b, first);
        // a tail the leader doesn't have is not something it matched
        assert_eq!(a.peers[&2].matched, 10, "{name}");
        assert_eq!(terms(&b)[..10], ours, "{name}");
        let (added, o) = a.propose(some(1)).unwrap();
        assert_eq!(added, 11..12);
        pump(&mut a, &mut b, o.messages);
        assert_eq!(log_of(&a), log_of(&b), "{name}");
        assert_eq!(terms(&b).last(), Some(&8), "{name}");
        assert_eq!(a.peers[&2].matched, 11, "{name}");
    }
}

#[test]
fn a_rejection_costs_a_round_trip_per_term_not_per_entry() {
    let (ma, mb) = (mem(66), mem(67));
    let ours: Vec<Term> = [vec![1; 100], vec![3; 1000]].concat();
    let theirs: Vec<Term> = [vec![1; 100], vec![2; 1000]].concat();
    let (mut a, first) = leader_with(&ma, &ours, 5);
    let mut b = node_with(&mb, 2, 3, &theirs);
    let appends = pump(&mut a, &mut b, first);
    assert_eq!(log_of(&a), log_of(&b));
    assert!(appends <= 3, "{appends}");
}

#[test]
fn only_a_leader_takes_writes_and_a_refusal_changes_nothing() {
    let m = mem(68);
    let mut n = start(&m, 1, 3);
    let who = |n: &mut Node| match n.propose(some(1)) {
        Err(ProposeError::NotLeader { leader }) => leader,
        r => panic!("{r:?}"),
    };
    assert_eq!(who(&mut n), None);
    let _ = n.step(msg(2, 1, 1, beat(1))).unwrap();
    assert_eq!(who(&mut n), Some(2));
    let _ = time_out(&m, &mut n);
    assert_eq!(who(&mut n), None);

    let m = mem(69);
    let mut n = leader(&m, 3);
    let (added, o) = n.propose(Vec::new()).unwrap();
    assert_eq!((added, o), (1..1, Output::default()));
    // one entry's header, and the frame's count
    let most = MAX_FRAME_BODY - 24;
    match n.propose(vec![vec![0; most + 1]]) {
        Err(ProposeError::TooLarge { bytes }) => assert_eq!(bytes, MAX_FRAME_BODY + 1),
        r => panic!("{r:?}"),
    }
    assert_eq!(n.storage().last_index(), 0);
    let (added, o) = n.propose(vec![vec![0; most]]).unwrap();
    assert_eq!((added, o.messages.len()), (1..2, 2));
    // and a follower can take the largest there is
    let mut f = start(&mem(70), 2, 3);
    let o = f.step(o.messages[0].clone()).unwrap();
    assert_eq!(result(&o), AppendResult::Matched(1));
}

#[test]
fn a_leader_that_cant_store_a_write_stops_and_sends_nothing() {
    let m = mem(71);
    let dying = Dying::new(&m, u64::MAX);
    let mut n = node_on(Arc::new(DyingEnv(dying.clone())), 1, 3).unwrap();
    let _ = time_out(&m, &mut n);
    let _ = n
        .step(msg(2, 1, 1, Body::VoteReply { granted: true }))
        .unwrap();
    *dying.budget.lock().unwrap() = 0;
    for _ in 0..2 {
        assert!(matches!(n.propose(some(1)), Err(ProposeError::Stopped(_))));
    }
    assert!(n.tick().is_err());
}

#[test]
fn one_append_with_entries_at_a_time() {
    let m = mem(72);
    let mut n = leader(&m, 3); // sent heartbeats 1 and 2
    let to_2 =
        |o: Output| -> Vec<Message> { o.messages.into_iter().filter(|m| m.to == 2).collect() };
    let first = to_2(n.propose(some(1)).unwrap().1);
    assert_eq!(first[0].body, {
        let mut b = append(3, (0, 0), &[1]);
        if let Body::Append { entries, .. } = &mut b {
            entries[0].data = b"x".to_vec();
        }
        b
    });
    assert_eq!(to_2(n.propose(some(2)).unwrap().1), [], "still unanswered");
    m.advance(50 * MS);
    let beat = to_2(n.tick().unwrap());
    assert!(is_beat(&beat[0]), "{beat:?}");

    let answer = |n: &mut Node, seq, r| {
        n.step(msg(2, 1, 1, append_reply(seq, 0, r)))
            .unwrap()
            .messages
    };
    // to the election's heartbeat: counts, but doesn't free the slot
    assert_eq!(answer(&mut n, 1, AppendResult::Matched(0)), []);
    // to the entries: now the other two go, in one message
    let next = answer(&mut n, 3, AppendResult::Matched(1));
    match &next[..] {
        [Message {
            body:
                Body::Append {
                    seq,
                    prev_index: 1,
                    entries,
                    ..
                },
            ..
        }] => {
            assert_eq!(entries.len(), 2);
            // that got lost, and a later heartbeat's answer shows it
            m.advance(50 * MS);
            let _ = n.tick().unwrap();
            assert_eq!(answer(&mut n, seq - 1, AppendResult::Matched(1)), []);
            let again = answer(&mut n, seq + 1, AppendResult::Matched(1));
            assert_eq!(again.len(), 1);
            assert!(!is_beat(&again[0]));
        }
        m => panic!("{m:?}"),
    }
}

#[test]
fn late_and_impossible_answers_teach_a_leader_nothing_wrong() {
    let m = mem(73);
    let (mut n, _) = leader_with(&m, &[1, 1, 2, 2], 3);
    let say = |n: &mut Node, seq, prev, r| {
        let _ = n.step(msg(2, 1, 3, append_reply(seq, prev, r))).unwrap();
        let p = n.peers[&2];
        assert!(p.matched < p.next && p.next <= 5, "{p:?}");
        (p.matched, p.next)
    };
    use AppendResult::*;
    // more than we have, for an append never sent, or in our own term "stale"
    assert_eq!(say(&mut n, 1, 4, Matched(5)), (0, 5));
    assert_eq!(say(&mut n, 99, 4, Matched(4)), (0, 5));
    assert_eq!(say(&mut n, 1, 4, StaleTerm), (0, 5));
    // a hint that goes up still goes down
    assert_eq!(say(&mut n, 1, 4, Rejected { hint: Index::MAX }), (0, 4));
    let seq = n.peers[&2].in_flight.unwrap();
    assert_eq!(say(&mut n, seq, 3, Matched(4)), (4, 5));
    // everything from before that is old news
    assert_eq!(say(&mut n, 1, 4, Rejected { hint: 0 }), (4, 5));
    assert_eq!(say(&mut n, seq, 3, Matched(3)), (4, 5));
    // nor does a rejection move the guess twice, or from where it was before
    let (mut n, _) = leader_with(&mem(79), &[1, 1, 2, 2], 3);
    assert_eq!(say(&mut n, 1, 4, Rejected { hint: 1 }), (0, 2));
    let seq = n.peers[&2].in_flight.unwrap();
    assert_eq!(say(&mut n, 1, 1, Rejected { hint: 0 }), (0, 2));
    assert_eq!(say(&mut n, seq, 4, Rejected { hint: 3 }), (0, 2));
    // and one from a stranger is none at all
    let _ = n
        .step(msg(9, 1, 3, append_reply(1, 4, Matched(4))))
        .unwrap();
    assert_eq!(n.peers.len(), 2);
}

#[test]
fn a_replaced_leader_finds_out_and_steps_down() {
    let m = mem(74);
    let mut old = leader(&m, 3);
    let mut f = start(&mem(75), 2, 3);
    let _ = f.step(msg(3, 2, 2, beat(1))).unwrap();
    let (_, o) = old.propose(some(1)).unwrap();
    let o = f.step(o.messages[0].clone()).unwrap();
    assert_eq!(result(&o), AppendResult::StaleTerm);
    assert!(log_of(&f).is_empty());
    let _ = old.step(o.messages[0].clone()).unwrap();
    assert_eq!(
        (old.role(), old.term()),
        (&Role::Follower { leader: None }, 2)
    );
}

// ---- a cluster ----

#[test]
fn a_blank_follower_gets_more_entries_than_fit_in_a_frame() {
    // empty entries: all header, 22 MB of it
    const N: u64 = 1_100_000;
    let (ma, mb) = (mem(76), mem(77));
    let mut s = storage_with(&ma, 1, &[1]);
    let all = entries(2, &vec![1; N as usize - 1]);
    for part in all.chunks(500_000) {
        s.append(part).unwrap();
    }
    drop((s, all));
    let mut a = start(&ma, 1, 3);
    let _ = time_out(&ma, &mut a);
    let vote = msg(3, 1, a.term(), Body::VoteReply { granted: true });
    let first = a.step(vote).unwrap().messages;
    let mut b = start(&mb, 2, 3);
    let appends = pump(&mut a, &mut b, first);
    assert_eq!(b.storage().last_index(), N);
    assert_eq!(a.peers[&2].matched, N);
    assert!((22..30).contains(&appends), "{appends}");
}

/// A cluster whose messages take 30ms each way, with a leader.
fn far_apart(logs: &[&[Term]], seed: u64) -> (Sim, NodeId) {
    let mut sim = Sim::new(logs.len() as u64, seed);
    sim.delay = 30;
    for (id, terms) in (1..).zip(logs) {
        sim.nodes.remove(&id);
        drop(storage_with(&sim.mems[&id], id, terms));
        sim.restart(id);
    }
    let id = sim.elect(BOUND_MS, "far apart");
    (sim, id)
}

#[test]
fn a_follower_that_is_always_behind_has_one_append_on_the_way() {
    let (mut sim, id) = far_apart(&[&[], &[], &[]], 1);
    let term = sim.nodes[&id].term();
    sim.writes = Some(1);
    sim.batches.clear();
    for _ in 0..6000 {
        sim.run_ms();
    }
    sim.check("behind");
    assert_eq!((sim.agreed(), sim.nodes[&id].term()), (Some(id), term));
    for (link, n) in &sim.batches {
        // 6000ms of 60ms round trips
        assert!((90..=101).contains(n), "{link:?}: {n} appends");
    }
    let last = |id: NodeId| sim.logs[&id].len();
    for f in (1..=3).filter(|&f| f != id) {
        // three writes' worth a millisecond, two round trips
        assert!(last(f) + 3 * 130 > last(id), "{} of {}", last(f), last(id));
    }
}

#[test]
fn logs_that_differ_in_many_terms_are_repaired_without_an_election() {
    // the first entry is shared, then nine terms each that the other lacks
    let odd: Vec<Term> = (1..20).step_by(2).flat_map(|t| [t; 3]).collect();
    let even: Vec<Term> = [
        vec![1; 3],
        (2..19).step_by(2).flat_map(|t| [t; 3]).collect(),
    ]
    .concat();
    for seed in 0..20 {
        let ctx = format!("seed {seed}");
        let (mut sim, id) = far_apart(&[&odd, &odd, &even], seed);
        assert_ne!(id, 3, "{ctx}");
        let term = sim.nodes[&id].term();
        let mut ms = 0;
        while sim.logs[&3] != sim.logs[&id] {
            sim.run_ms();
            sim.check(&ctx);
            ms += 1;
            assert!(ms < 2000, "{ctx}: {:?}", sim.nodes);
        }
        assert_eq!((sim.agreed(), sim.nodes[&id].term()), (Some(id), term));
    }
}

#[test]
fn writes_without_a_break_on_a_slow_disk_keep_the_leader() {
    // node 1 fsyncs for 40ms and never gets to call `tick`
    let m = mem(78);
    let dying = Dying::new(&m, u64::MAX);
    let mut n = node_on(Arc::new(DyingEnv(dying.clone())), 1, 3).unwrap();
    let _ = time_out(&m, &mut n);
    let _ = n
        .step(msg(2, 1, 1, Body::VoteReply { granted: true }))
        .unwrap();
    let nanos = (40 * MS).as_nanos() as u64;
    dying.sync_nanos.store(nanos, Ordering::SeqCst);
    let mut heard = m.now();
    for _ in 0..100 {
        let (_, o) = n.propose(some(1)).unwrap();
        // the peers never answer, so it's heartbeats that count
        if o.messages.iter().any(|m| m.to == 2) {
            let gap = m.now() - heard;
            assert!(gap < 150 * MS, "{gap:?} of silence");
            heard = m.now();
        }
    }
    assert!(m.now() - heard < 150 * MS);
}

#[test]
fn the_checker_catches_followers_that_skip_the_check_or_the_fsync() {
    // a skipped check does harm only once two logs have parted ways
    for (bug, enough) in [(Bug::ForgetsEntries, 15), (Bug::SkipsCheck, 7)] {
        let caught = (0..20)
            .filter(|&seed| chaos(3, seed, bug).broken.is_some())
            .count();
        assert!(caught >= enough, "only {caught} of 20 runs caught it");
    }
}
