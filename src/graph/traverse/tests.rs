#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use super::*;
use crate::env::{EnvRef, MemEnv};
use crate::json::{self, Limits as JsonLimits};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn db(seed: u64) -> (Arc<MemEnv>, Engine) {
    let m = Arc::new(MemEnv::new(seed));
    let env: EnvRef = m.clone();
    let e = Engine::open_with_env(&env, "db").unwrap();
    (m, e)
}

fn j(s: &str) -> Value {
    json::parse(s, JsonLimits::default()).unwrap()
}

fn node(e: &Engine, id: &str) {
    e.graph_add_node("g", id, &j("{}")).unwrap();
}

fn edge(e: &Engine, s: &str, l: &str, d: &str) {
    for id in [s, d] {
        if e.graph_node("g", id).unwrap().is_none() {
            node(e, id);
        }
    }
    e.graph_add_edge("g", s, l, d, &j("{}")).unwrap();
}

fn hop(way: Way, label: Option<&str>) -> Hop {
    Hop {
        way,
        label: label.map(str::to_string),
    }
}

fn t(start: &str, hops: Vec<Hop>, mode: Mode) -> Traversal {
    Traversal {
        start: start.into(),
        hops,
        mode,
        filter: None,
        limits: Limits::default(),
    }
}

fn ends(r: &Traversed) -> Vec<String> {
    r.paths.iter().map(|p| p.end().to_string()).collect()
}

fn out(n: usize) -> Vec<Hop> {
    vec![hop(Way::Out, None); n]
}

#[test]
fn a_cycle_ends() {
    let (_m, e) = db(1);
    edge(&e, "a", "L", "b");
    edge(&e, "b", "L", "c");
    edge(&e, "c", "L", "a");
    let r = e.graph_traverse("g", &t("a", out(10), Mode::Bfs)).unwrap();
    assert_eq!(ends(&r), ["b", "c"]);
    assert!(!r.truncated);
    assert_eq!(r.paths[1].nodes, ["a", "b", "c"]);
    // k-hop follows the cycle round: 3 hops from a is a again
    let r = e.graph_traverse("g", &t("a", out(3), Mode::KHop)).unwrap();
    assert_eq!(ends(&r), ["a"]);
    assert_eq!(r.paths[0].nodes, ["a", "b", "c", "a"]);
}

#[test]
fn a_self_loop_is_one_step() {
    let (_m, e) = db(2);
    edge(&e, "a", "L", "a");
    edge(&e, "a", "L", "b");
    let r = e.graph_traverse("g", &t("a", out(4), Mode::Bfs)).unwrap();
    assert_eq!(ends(&r), ["b"]);
    let r = e.graph_traverse("g", &t("a", out(1), Mode::KHop)).unwrap();
    assert_eq!(ends(&r), ["a", "b"]);
}

/// The architect's case: a shortcut to c at hop 1 must not hide the
/// FOLLOWS then LIKES pattern reaching c at hop 2.
#[test]
fn a_shortcut_doesnt_hide_a_pattern_match() {
    let (_m, e) = db(3);
    edge(&e, "a", "FOLLOWS", "b");
    edge(&e, "b", "LIKES", "c");
    edge(&e, "a", "FOLLOWS", "c");
    let hops = vec![hop(Way::Out, Some("FOLLOWS")), hop(Way::Out, Some("LIKES"))];
    let r = e
        .graph_traverse("g", &t("a", hops.clone(), Mode::KHop))
        .unwrap();
    assert_eq!(ends(&r), ["c"]);
    assert_eq!(r.paths[0].nodes, ["a", "b", "c"]);
    let labels: Vec<_> = r.paths[0].steps.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(labels, ["FOLLOWS", "LIKES"]);
    // Bfs reaches c first at depth 1 and keeps that
    let r = e.graph_traverse("g", &t("a", hops, Mode::Bfs)).unwrap();
    assert_eq!(ends(&r), ["b", "c"]);
    assert_eq!(r.paths[1].nodes, ["a", "c"]);
}

#[test]
fn in_and_both_record_the_direction() {
    let (_m, e) = db(4);
    edge(&e, "a", "K", "b");
    edge(&e, "c", "K", "b");
    edge(&e, "b", "K", "d");
    let r = e
        .graph_traverse("g", &t("b", vec![hop(Way::In, None)], Mode::KHop))
        .unwrap();
    assert_eq!(ends(&r), ["a", "c"]);
    assert_eq!(r.paths[0].steps[0].dir, Dir::In);
    let r = e
        .graph_traverse("g", &t("b", vec![hop(Way::Both, Some("K"))], Mode::KHop))
        .unwrap();
    assert_eq!(ends(&r), ["d", "a", "c"]);
    let dirs: Vec<_> = r.paths.iter().map(|p| p.steps[0].dir).collect();
    assert_eq!(dirs, [Dir::Out, Dir::In, Dir::In]);
    // mixed hops: in to a and c, then out from them to b
    let r = e
        .graph_traverse(
            "g",
            &t(
                "b",
                vec![hop(Way::In, None), hop(Way::Out, None)],
                Mode::KHop,
            ),
        )
        .unwrap();
    assert_eq!(ends(&r), ["b"]);
}

#[test]
fn label_filter_per_hop() {
    let (_m, e) = db(5);
    edge(&e, "a", "X", "b");
    edge(&e, "a", "Y", "c");
    edge(&e, "b", "Y", "d");
    edge(&e, "b", "X", "e");
    let hops = vec![hop(Way::Out, Some("X")), hop(Way::Out, Some("Y"))];
    let r = e.graph_traverse("g", &t("a", hops, Mode::KHop)).unwrap();
    assert_eq!(ends(&r), ["d"]);
}

#[test]
fn the_property_filter_checks_end_nodes() {
    let (_m, e) = db(6);
    e.graph_add_node("g", "a", &j(r#"{"city":"Austin"}"#))
        .unwrap();
    e.graph_add_node("g", "b", &j(r#"{"city":"Boston"}"#))
        .unwrap();
    e.graph_add_node("g", "c", &j(r#"{"city":"Austin"}"#))
        .unwrap();
    edge(&e, "a", "L", "b");
    edge(&e, "b", "L", "c");
    let mut q = t("a", out(2), Mode::Bfs);
    q.filter = Some(PropFilter {
        field: "city".into(),
        equals: j(r#""Austin""#),
    });
    let r = e.graph_traverse("g", &q).unwrap();
    // b is walked through but filtered out as a result
    assert_eq!(ends(&r), ["c"]);
    assert_eq!(r.hops[0].filtered, 1);
}

#[test]
fn exactly_max_results_isnt_truncated() {
    let (_m, e) = db(7);
    for i in 0..10 {
        edge(&e, "hub", "L", &format!("n{i}"));
    }
    let mut q = t("hub", out(1), Mode::KHop);
    q.limits.max_results = 10;
    let r = e.graph_traverse("g", &q).unwrap();
    assert_eq!((r.paths.len(), r.truncated), (10, false));
    q.limits.max_results = 9;
    let r = e.graph_traverse("g", &q).unwrap();
    assert_eq!(
        (r.paths.len(), r.truncated, r.reason),
        (9, true, Some(Stop::Results))
    );
    assert_eq!(r.stopped_at, Some(0));
}

#[test]
fn a_hub_stops_at_the_visit_budget() {
    let (_m, e) = db(8);
    node(&e, "hub");
    for i in 0..5_000 {
        edge(&e, "hub", "L", &format!("n{i:05}"));
    }
    let mut q = t("hub", out(2), Mode::Bfs);
    q.limits.max_visits = 1_000;
    let r = e.graph_traverse("g", &q).unwrap();
    assert!(r.truncated);
    assert_eq!(r.reason, Some(Stop::Visits));
    assert_eq!(r.visits, 1_000, "never past the budget");
    assert_eq!(r.paths.len(), 1_000);
    // with room, the whole hub, and the per-hop numbers add up
    q.limits.max_visits = 100_000;
    q.limits.max_results = 10_000;
    let r = e.graph_traverse("g", &q).unwrap();
    assert!(!r.truncated);
    assert_eq!(r.hops[0].rows, 5_000);
    assert_eq!(r.hops[0].new_nodes, 5_000);
    assert!(r.hops[0].bytes > 5_000 * 8);
    assert_eq!(r.visits, 5_000);
}

#[test]
fn a_walk_that_runs_out_of_time_says_so() {
    let (m, e) = db(9);
    for i in 0..3_000 {
        edge(&e, "hub", "L", &format!("n{i:05}"));
    }
    let done = Arc::new(AtomicBool::new(false));
    let clock = {
        let (m, done) = (m.clone(), done.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                m.advance(Duration::from_secs(1));
                std::thread::yield_now();
            }
        })
    };
    let mut q = t("hub", out(2), Mode::Bfs);
    q.limits.max_results = MAX_RESULTS;
    q.limits.max_visits = MAX_VISITS;
    let mut timed_out = false;
    for _ in 0..20 {
        let r = e.graph_traverse("g", &q).unwrap();
        if r.reason == Some(Stop::Timeout) {
            // it may stop after every node is found but before the next depth
            assert!(r.truncated && r.paths.len() <= 3_000);
            timed_out = true;
            break;
        }
    }
    done.store(true, Ordering::SeqCst);
    clock.join().unwrap();
    assert!(timed_out, "the virtual clock never ran past the deadline");
}

#[test]
fn bad_input_is_refused() {
    let (_m, e) = db(10);
    node(&e, "a");
    let ok = t("a", out(1), Mode::Bfs);
    assert!(e.graph_traverse("g", &ok).is_ok());
    assert!(matches!(
        e.graph_traverse("g", &t("nope", out(1), Mode::Bfs)),
        Err(GraphError::NotFound(_))
    ));
    let bad = |f: &dyn Fn(&mut Traversal)| {
        let mut q = ok.clone();
        f(&mut q);
        assert!(
            matches!(e.graph_traverse("g", &q), Err(GraphError::Invalid(_))),
            "{q:?}"
        );
    };
    bad(&|q| q.hops.clear());
    bad(&|q| q.hops = out(MAX_HOPS + 1));
    bad(&|q| q.hops = vec![hop(Way::Out, Some("bad label"))]);
    bad(&|q| q.start = String::new());
    bad(&|q| q.limits.max_visits = 0);
    bad(&|q| q.limits.max_visits = MAX_VISITS + 1);
    bad(&|q| q.limits.max_results = 0);
    bad(&|q| q.limits.max_results = MAX_RESULTS + 1);
    bad(&|q| q.limits.timeout = Duration::ZERO);
    bad(&|q| q.limits.timeout = MAX_TIMEOUT + Duration::from_secs(1));
    bad(&|q| {
        q.filter = Some(PropFilter {
            field: String::new(),
            equals: Value::Null,
        })
    });
    assert!(matches!(
        e.graph_traverse("bad\0graph", &ok),
        Err(GraphError::Invalid(_))
    ));
}

#[test]
fn writers_during_a_walk_never_break_it() {
    let (_m, e) = db(11);
    for i in 0..40 {
        for k in 0..40 {
            if (i * 7 + k) % 3 == 0 {
                edge(&e, &format!("n{i}"), "L", &format!("n{k}"));
            }
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (e, stop) = (e.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut x = 1u64;
            while !stop.load(Ordering::SeqCst) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let (s, d) = (format!("n{}", x % 40), format!("n{}", (x >> 8) % 40));
                match x % 4 {
                    0 => {
                        e.graph_remove_node("g", &s).unwrap();
                    }
                    1 => {
                        e.graph_remove_edge("g", &s, "L", &d).unwrap();
                    }
                    2 => e.graph_add_node("g", &s, &Value::Object(vec![])).unwrap(),
                    _ => {
                        let _ = e.graph_add_edge("g", &s, "L", &d, &Value::Object(vec![]));
                    }
                }
            }
        })
    };
    let mut q = t("n0", out(4), Mode::Bfs);
    q.filter = None;
    for i in 0..200 {
        q.start = format!("n{}", i % 40);
        q.mode = if i % 2 == 0 { Mode::Bfs } else { Mode::KHop };
        match e.graph_traverse("g", &q) {
            Ok(r) => {
                for p in &r.paths {
                    assert_eq!(p.nodes.len(), p.steps.len() + 1);
                    assert_eq!(p.nodes[0], q.start);
                }
            }
            // the start was removed between walks
            Err(GraphError::NotFound(_)) => {}
            Err(x) => panic!("{x}"),
        }
    }
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();
}

/// A small graph as a map: (src, label, dst).
type Model = BTreeSet<(String, String, String)>;

fn next_level(m: &Model, from: &BTreeSet<String>, h: &Hop) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (s, l, d) in m {
        if h.label.as_ref().is_some_and(|x| x != l) {
            continue;
        }
        if matches!(h.way, Way::Out | Way::Both) && from.contains(s) {
            out.insert(d.clone());
        }
        if matches!(h.way, Way::In | Way::Both) && from.contains(d) {
            out.insert(s.clone());
        }
    }
    out
}

/// Reference answers: KHop is the set reached by applying each hop to the
/// whole previous level; Bfs is every node first reached at depth 1..=k.
fn reference(m: &Model, q: &Traversal) -> BTreeSet<String> {
    let mut level = BTreeSet::from([q.start.clone()]);
    let mut seen = level.clone();
    let mut bfs = BTreeSet::new();
    for h in &q.hops {
        let next = next_level(m, &level, h);
        match q.mode {
            Mode::KHop => level = next,
            Mode::Bfs => {
                level = next.difference(&seen).cloned().collect();
                seen.extend(level.iter().cloned());
                bfs.extend(level.iter().cloned());
            }
        }
    }
    match q.mode {
        Mode::KHop => level,
        Mode::Bfs => bfs,
    }
}

fn check_paths(m: &Model, q: &Traversal, r: &Traversed) {
    for p in &r.paths {
        assert_eq!(p.nodes[0], q.start);
        for (i, s) in p.steps.iter().enumerate() {
            let (a, b) = (&p.nodes[i], &p.nodes[i + 1]);
            let e = match s.dir {
                Dir::Out => (a.clone(), s.label.clone(), b.clone()),
                Dir::In => (b.clone(), s.label.clone(), a.clone()),
            };
            assert!(m.contains(&e), "path step {e:?} isn't an edge");
        }
    }
}

#[test]
fn model_test_against_a_reference_matcher() {
    let m_env = Arc::new(MemEnv::new(12));
    let env: EnvRef = m_env.clone();
    let mut e = Engine::open_with_env(&env, "db").unwrap();
    let mut model = Model::new();
    let ids = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let labels = ["X", "Y"];
    let ways = [Way::Out, Way::In, Way::Both];
    let mut x = 99u64;
    let mut rnd = move |n: usize| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % n as u64) as usize
    };
    for id in ids {
        node(&e, id);
    }
    let mut checked = 0;
    for step in 0..300 {
        let (s, l, d) = (ids[rnd(8)], labels[rnd(2)], ids[rnd(8)]);
        if rnd(4) == 0 {
            e.graph_remove_edge("g", s, l, d).unwrap();
            model.remove(&(s.into(), l.into(), d.into()));
        } else {
            e.graph_add_edge("g", s, l, d, &Value::Object(vec![]))
                .unwrap();
            model.insert((s.into(), l.into(), d.into()));
        }
        match step % 50 {
            20 => e.flush().unwrap(),
            35 => e.compact().unwrap(),
            49 => {
                drop(e);
                e = Engine::open_with_env(&env, "db").unwrap();
            }
            _ => {}
        }
        if step % 5 == 0 {
            let hops = (0..1 + rnd(4))
                .map(|_| Hop {
                    way: ways[rnd(3)],
                    label: if rnd(2) == 0 {
                        None
                    } else {
                        Some(labels[rnd(2)].into())
                    },
                })
                .collect();
            let mode = if rnd(2) == 0 { Mode::KHop } else { Mode::Bfs };
            let q = t(ids[rnd(8)], hops, mode);
            let r = e.graph_traverse("g", &q).unwrap();
            assert!(!r.truncated);
            let got: BTreeSet<String> = ends(&r).into_iter().collect();
            assert_eq!(got.len(), r.paths.len(), "a node came back twice: {q:?}");
            assert_eq!(got, reference(&model, &q), "{q:?}");
            check_paths(&model, &q, &r);
            // deterministic
            assert_eq!(e.graph_traverse("g", &q).unwrap().paths, r.paths);
            checked += 1;
        }
    }
    assert!(checked >= 60);
}

#[test]
fn the_result_byte_cap_stops_the_walk() {
    let (_m, e) = db(13);
    for i in 0..10 {
        edge(&e, "hub", "L", &format!("n{i:05}"));
    }
    // each path: "hub" + "n0000i" + label "L" and its separator = 11 bytes
    let mut q = t("hub", out(1), Mode::KHop);
    q.limits.max_result_bytes = 55;
    let r = e.graph_traverse("g", &q).unwrap();
    assert_eq!(
        (r.paths.len(), r.truncated, r.reason),
        (5, true, Some(Stop::Results))
    );
    q.limits.max_result_bytes = 110;
    let r = e.graph_traverse("g", &q).unwrap();
    assert_eq!((r.paths.len(), r.truncated), (10, false));
    q.limits.max_result_bytes = 0;
    assert!(matches!(
        e.graph_traverse("g", &q),
        Err(GraphError::Invalid(_))
    ));
}
