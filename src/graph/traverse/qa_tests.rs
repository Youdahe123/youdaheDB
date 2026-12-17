//! Adversarial QA tests for #99 (graph traversals).
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use super::*;
use crate::engine::WriteBatch;
use crate::env::{EnvRef, MemEnv};
use crate::graph::{in_key, node_key, out_key, MAX_ID_LEN, MAX_NAME_LEN};
use crate::json::{self, Limits as JsonLimits};
use std::collections::BTreeSet;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

fn db(seed: u64) -> (Arc<MemEnv>, Engine) {
    let m = Arc::new(MemEnv::new(seed));
    let env: EnvRef = m.clone();
    let e = Engine::open_with_env(&env, "db").unwrap();
    (m, e)
}

fn j(s: &str) -> Value {
    json::parse(s, JsonLimits::default()).unwrap()
}

fn node(e: &Engine, id: &str, props: &str) {
    e.graph_add_node("g", id, &j(props)).unwrap();
}

fn edge(e: &Engine, s: &str, l: &str, d: &str) {
    for id in [s, d] {
        if e.graph_node("g", id).unwrap().is_none() {
            node(e, id, "{}");
        }
    }
    e.graph_add_edge("g", s, l, d, &j("{}")).unwrap();
}

/// Writes nodes and edges straight as keys, in large batches: much faster
/// than one durable write per edge, and the same bytes `graph_add_*` write.
fn bulk(e: &Engine, nodes: &[(String, String)], edges: &[(String, String, String)]) {
    for chunk in nodes.chunks(2000) {
        let mut b = WriteBatch::new();
        b.put("\0g\0g", "{}");
        for (id, props) in chunk {
            b.put(&node_key("g", id), props);
        }
        e.write_system(b).unwrap();
    }
    for chunk in edges.chunks(2000) {
        let mut b = WriteBatch::new();
        for (s, l, d) in chunk {
            b.put(&out_key("g", s, l, d), "{}")
                .put(&in_key("g", d, l, s), "");
        }
        e.write_system(b).unwrap();
    }
}

fn hop(way: Way, label: Option<&str>) -> Hop {
    Hop {
        way,
        label: label.map(str::to_string),
    }
}

fn trav(start: &str, hops: Vec<Hop>, mode: Mode) -> Traversal {
    Traversal {
        start: start.into(),
        hops,
        mode,
        filter: None,
        limits: Limits {
            max_visits: MAX_VISITS,
            max_results: MAX_RESULTS,
            timeout: MAX_TIMEOUT,
            max_result_bytes: MAX_RESULT_BYTES,
        },
    }
}

fn ends(r: &Traversed) -> Vec<String> {
    r.paths.iter().map(|p| p.end().to_string()).collect()
}

fn rows(r: &Traversed) -> usize {
    r.hops.iter().map(|h| h.rows).sum()
}

fn is_invalid_data(r: &GraphResult<Traversed>) -> bool {
    matches!(r, Err(GraphError::Io(x)) if x.kind() == io::ErrorKind::InvalidData)
}

/// A hub with `n` out-edges and `n` in-edges (so `Both` crosses pages in
/// both directions), each spoke with one more out-edge, every third spoke
/// tagged `{"k":1}`, plus a few two-way links so `Both` sees duplicates.
fn hub_graph(seed: u64, n: usize) -> Engine {
    let (_m, e) = db(seed);
    let mut nodes = vec![("hub".to_string(), "{}".to_string())];
    let mut edges = Vec::new();
    for i in 0..n {
        let o = format!("o{i:05}");
        let p = format!("p{i:05}");
        let tag = if i % 3 == 0 {
            r#"{"k":1}"#
        } else {
            r#"{"k":2}"#
        };
        nodes.push((o.clone(), tag.into()));
        nodes.push((p.clone(), tag.into()));
        nodes.push((format!("x{i:05}"), r#"{"k":1}"#.into()));
        let l = if i % 2 == 0 { "A" } else { "B" };
        edges.push(("hub".into(), l.into(), o.clone()));
        edges.push((p.clone(), l.into(), "hub".into()));
        edges.push((o.clone(), "A".into(), format!("x{i:05}")));
        if i % 10 == 0 {
            // o_i also points back: Both reaches it out and in
            edges.push((o.clone(), "A".into(), "hub".into()));
            edges.push(("hub".into(), "B".into(), p.clone()));
        }
    }
    bulk(&e, &nodes, &edges);
    e
}

// ---- visit budget ----

#[test]
fn the_visit_budget_is_never_exceeded_and_truncation_is_a_prefix() {
    let e = hub_graph(1, 700);
    let shapes: Vec<(Mode, Vec<Hop>, bool)> = vec![
        (Mode::Bfs, vec![hop(Way::Both, None); 3], false),
        (Mode::Bfs, vec![hop(Way::Both, None); 3], true),
        (Mode::KHop, vec![hop(Way::Both, None); 2], false),
        (Mode::KHop, vec![hop(Way::Both, None); 2], true),
        (
            Mode::KHop,
            vec![hop(Way::Both, Some("A")), hop(Way::Out, Some("A"))],
            true,
        ),
        (
            Mode::Bfs,
            vec![hop(Way::Out, Some("B")), hop(Way::Both, None)],
            true,
        ),
    ];
    for (mode, hops, filtered) in shapes {
        let mut q = trav("hub", hops, mode);
        if filtered {
            q.filter = Some(PropFilter {
                field: "k".into(),
                equals: j("1"),
            });
        }
        let full = e.graph_traverse("g", &q).unwrap();
        assert!(!full.truncated, "{mode:?}: full run truncated");
        let need = full.visits;
        let mut budgets = vec![1, 2, 3, 7, 100, 255, 256, 257, 300, 511, 512, 513, 1000];
        budgets.extend([need - 1, need, need + 1, 2 * need]);
        for b in budgets {
            if b == 0 {
                continue;
            }
            q.limits.max_visits = b;
            let r = e.graph_traverse("g", &q).unwrap();
            let ctx = format!("{mode:?} filter={filtered} budget={b} need={need}");
            assert!(r.visits <= b, "{ctx}: visits {} > budget", r.visits);
            assert!(rows(&r) <= r.visits, "{ctx}: rows {} > visits", rows(&r));
            if !filtered {
                assert_eq!(rows(&r), r.visits, "{ctx}: no filter, visits are rows");
            }
            let got = ends(&r);
            let want = ends(&full);
            assert!(
                want.starts_with(&got),
                "{ctx}: a truncated walk isn't a prefix of the full one"
            );
            if b >= need {
                assert_eq!(got, want, "{ctx}");
            }
            if r.truncated {
                assert_eq!(r.reason, Some(Stop::Visits), "{ctx}");
                assert!(r.stopped_at.is_some(), "{ctx}");
            } else {
                assert_eq!(got, want, "{ctx}: not truncated but results missing");
            }
            let mut uniq = BTreeSet::new();
            if mode == Mode::Bfs {
                for g in &got {
                    assert!(uniq.insert(g.clone()), "{ctx}: Bfs repeated {g}");
                }
            }
        }
    }
}

#[test]
fn a_budget_that_exactly_covers_the_walk_isnt_truncated() {
    // mirror of exactly_max_results_isnt_truncated: the walk read every row
    // it would read with an unlimited budget, so nothing was cut off
    let e = hub_graph(2, 300);
    for (mode, hops) in [
        (Mode::Bfs, vec![hop(Way::Out, None)]),
        (Mode::Bfs, vec![hop(Way::Both, None)]),
        (Mode::KHop, vec![hop(Way::Out, None); 2]),
    ] {
        let mut q = trav("hub", hops, mode);
        let full = e.graph_traverse("g", &q).unwrap();
        q.limits.max_visits = full.visits;
        let r = e.graph_traverse("g", &q).unwrap();
        assert_eq!(ends(&r), ends(&full));
        assert!(
            !r.truncated,
            "{mode:?}: budget == visits needed ({}) reported truncated at depth {:?}",
            full.visits, r.stopped_at
        );
    }
}

// ---- max_results ----

#[test]
fn max_results_with_a_filter() {
    let e = hub_graph(3, 600);
    let mut q = trav("hub", vec![hop(Way::Out, None)], Mode::Bfs);
    q.filter = Some(PropFilter {
        field: "k".into(),
        equals: j("1"),
    });
    let full = e.graph_traverse("g", &q).unwrap();
    let matches = full.paths.len();
    // every third o_i, plus the p_i that hub also points at (i % 30 == 0)
    assert_eq!(matches, 220);
    for k in [1, 2, 219, 220, 221, 1000] {
        q.limits.max_results = k;
        let r = e.graph_traverse("g", &q).unwrap();
        assert!(r.paths.len() <= k, "k={k}: {} results", r.paths.len());
        assert_eq!(r.paths.len(), k.min(matches), "k={k}");
        assert_eq!(r.truncated, k < matches, "k={k}: truncated={}", r.truncated);
        if r.truncated {
            assert_eq!(r.reason, Some(Stop::Results));
        }
        for p in &r.paths {
            let props = e.graph_node("g", p.end()).unwrap().unwrap();
            assert_eq!(props.get("k"), Some(&j("1")), "{} isn't a match", p.end());
        }
    }
}

// ---- size and depth ----

#[test]
fn a_huge_hub_with_tiny_budgets() {
    let n = 200_000;
    let (_m, e) = db(4);
    let mut nodes = vec![("hub".to_string(), "{}".to_string())];
    let mut edges = Vec::with_capacity(n);
    for i in 0..n {
        let s = format!("s{i:07}");
        nodes.push((s.clone(), "{}".into()));
        edges.push(("hub".into(), "L".into(), s));
    }
    bulk(&e, &nodes, &edges);
    for b in [1, 2, 255, 256, 257, 1000] {
        for mode in [Mode::Bfs, Mode::KHop] {
            let mut q = trav("hub", vec![hop(Way::Both, None); 4], mode);
            q.limits.max_visits = b;
            let started = Instant::now();
            let r = e.graph_traverse("g", &q).unwrap();
            assert!(r.visits <= b, "budget {b}: {}", r.visits);
            assert!(r.truncated);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "budget {b} slow"
            );
        }
    }
    // the whole hub, with the result cap biting first
    let mut q = trav("hub", vec![hop(Way::Out, None)], Mode::Bfs);
    q.limits.max_results = 1000;
    let r = e.graph_traverse("g", &q).unwrap();
    assert_eq!(r.paths.len(), 1000);
    assert_eq!(r.reason, Some(Stop::Results));
    q.limits.max_results = MAX_RESULTS;
    let r = e.graph_traverse("g", &q).unwrap();
    assert_eq!(r.paths.len(), MAX_RESULTS);
    assert_eq!(r.reason, Some(Stop::Results));
    // rows come a page at a time, so at most one page past the cap
    assert!(r.visits <= MAX_RESULTS + PAGE_ROWS, "{}", r.visits);
}

#[test]
fn a_chain_at_sixteen_hops() {
    let (_m, e) = db(5);
    let ids: Vec<String> = (0..40).map(|i| format!("c{i:02}")).collect();
    for w in ids.windows(2) {
        edge(&e, &w[0], "N", &w[1]);
    }
    let r = e
        .graph_traverse("g", &trav("c00", vec![hop(Way::Out, None); 16], Mode::KHop))
        .unwrap();
    assert_eq!(ends(&r), ["c16"]);
    assert_eq!(r.paths[0].nodes, ids[..17]);
    assert_eq!(r.paths[0].steps.len(), 16);
    let r = e
        .graph_traverse("g", &trav("c00", vec![hop(Way::Out, None); 16], Mode::Bfs))
        .unwrap();
    assert_eq!(ends(&r), ids[1..17]);
    for (i, p) in r.paths.iter().enumerate() {
        assert_eq!(
            p.nodes.len(),
            i + 2,
            "witness for {} isn't shortest",
            p.end()
        );
    }
    // 17 hops is refused, and so is 0
    let r = e.graph_traverse("g", &trav("c00", vec![hop(Way::Out, None); 17], Mode::Bfs));
    assert!(matches!(r, Err(GraphError::Invalid(_))), "{r:?}");
    let r = e.graph_traverse("g", &trav("c00", vec![], Mode::Bfs));
    assert!(matches!(r, Err(GraphError::Invalid(_))), "{r:?}");
    // walking back along the chain with In from the far end
    let r = e
        .graph_traverse("g", &trav("c39", vec![hop(Way::In, None); 16], Mode::KHop))
        .unwrap();
    assert_eq!(ends(&r), ["c23"]);
}

#[test]
fn a_wide_fan_out_stays_bounded_by_visits() {
    // two levels of 300 x 300 = 90k leaves; the work and the bookkeeping
    // must follow the budget, not the graph
    let (_m, e) = db(6);
    let mut nodes = vec![("r".to_string(), "{}".to_string())];
    let mut edges = Vec::new();
    for i in 0..300 {
        let m = format!("m{i:03}");
        nodes.push((m.clone(), "{}".into()));
        edges.push(("r".into(), "L".into(), m.clone()));
        for k in 0..300 {
            let leaf = format!("l{i:03}_{k:03}");
            nodes.push((leaf.clone(), "{}".into()));
            edges.push((m.clone(), "L".into(), leaf));
        }
    }
    bulk(&e, &nodes, &edges);
    for b in [10, 1000, 50_000] {
        let mut q = trav("r", vec![hop(Way::Out, None); 3], Mode::Bfs);
        q.limits.max_visits = b;
        let r = e.graph_traverse("g", &q).unwrap();
        let new: usize = r.hops.iter().map(|h| h.new_nodes).sum();
        assert!(r.visits <= b);
        assert!(
            new <= r.visits,
            "budget {b}: {new} nodes from {} rows",
            r.visits
        );
        assert!(r.paths.len() <= r.visits);
        assert!(r.truncated);
    }
    let r = e
        .graph_traverse("g", &trav("r", vec![hop(Way::Out, None); 3], Mode::Bfs))
        .unwrap();
    assert_eq!(r.paths.len(), 300 + 90_000);
    assert!(!r.truncated);
}

#[test]
fn a_dense_cyclic_graph_at_sixteen_hops_in_khop() {
    // complete digraph, every pair both ways, plus self-loops: the number of
    // walks explodes (40^16), the per-depth dedup must keep it linear
    let (_m, e) = db(7);
    let n = 40;
    let ids: Vec<String> = (0..n).map(|i| format!("k{i:02}")).collect();
    let nodes: Vec<_> = ids.iter().map(|i| (i.clone(), "{}".to_string())).collect();
    let mut edges = Vec::new();
    for a in &ids {
        for b in &ids {
            edges.push((a.clone(), "E".into(), b.clone()));
        }
    }
    bulk(&e, &nodes, &edges);
    let q = trav("k00", vec![hop(Way::Both, None); 16], Mode::KHop);
    let started = Instant::now();
    let r = e.graph_traverse("g", &q).unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!r.truncated);
    assert_eq!(r.paths.len(), n);
    // depth 0 has one node, every later depth all n, each reading 2n rows
    assert_eq!(r.visits, 2 * n + 15 * n * 2 * n);
    for (d, h) in r.hops.iter().enumerate() {
        assert!(h.new_nodes <= n, "depth {d}: {} new nodes", h.new_nodes);
    }
    for p in &r.paths {
        assert_eq!(p.steps.len(), 16);
        assert_eq!(p.nodes.len(), 17);
    }
    // and with a budget it stops inside it
    for b in [1, 79, 80, 81, 5000] {
        let mut q = q.clone();
        q.limits.max_visits = b;
        let r = e.graph_traverse("g", &q).unwrap();
        assert!(r.visits <= b);
        assert!(r.truncated);
    }
}

// ---- names ----

#[test]
fn unicode_and_max_length_ids_and_labels() {
    let (_m, e) = db(8);
    let long = "é".repeat(256); // 512 bytes, 256 chars
    assert_eq!(long.len(), MAX_ID_LEN);
    let emoji = format!("{}x", "🦀".repeat(127)); // 509 bytes
    let label = "L".repeat(MAX_NAME_LEN);
    // ids that sort right next to "a"'s prefix end (NUL bumped to \u{1})
    let tricky = ["a", "a\u{1}", "a\u{1}b", "\u{1}", "a\u{7f}", "\u{10ffff}"];
    edge(&e, &long, &label, &emoji);
    edge(&e, &emoji, &label, "a");
    for t in &tricky[1..] {
        edge(&e, t, "X", "z");
    }
    edge(&e, "a", "Y", "y");
    let r = e
        .graph_traverse(
            "g",
            &trav(&long, vec![hop(Way::Out, Some(&label)); 3], Mode::Bfs),
        )
        .unwrap();
    assert_eq!(ends(&r), [emoji.clone(), "a".to_string()]);
    assert_eq!(r.paths[1].steps[1].label, label);
    let r = e
        .graph_traverse("g", &trav("a", vec![hop(Way::Out, None)], Mode::Bfs))
        .unwrap();
    assert_eq!(ends(&r), ["y"], "a's walk leaked into a\\u{{1}}...'s edges");
    let r = e
        .graph_traverse("g", &trav("a", vec![hop(Way::In, None); 2], Mode::Bfs))
        .unwrap();
    assert_eq!(ends(&r), [emoji.clone(), long.clone()]);
    // one byte over, one char over
    let over = format!("{long}x");
    let r = e.graph_traverse("g", &trav(&over, vec![hop(Way::Out, None)], Mode::Bfs));
    assert!(matches!(r, Err(GraphError::Invalid(_))), "{r:?}");
    let long_label = "L".repeat(MAX_NAME_LEN + 1);
    let r = e.graph_traverse(
        "g",
        &trav(&long, vec![hop(Way::Out, Some(&long_label))], Mode::Bfs),
    );
    assert!(matches!(r, Err(GraphError::Invalid(_))), "{r:?}");
    for bad in ["", "a\0b"] {
        let r = e.graph_traverse("g", &trav(bad, vec![hop(Way::Out, None)], Mode::Bfs));
        assert!(matches!(r, Err(GraphError::Invalid(_))), "{bad:?}: {r:?}");
    }
}

// ---- concurrency ----

#[test]
fn nodes_removed_mid_walk_with_the_filter_on() {
    let (_m, e) = db(9);
    let n = 1500;
    let mut nodes = vec![("hub".to_string(), "{}".to_string())];
    let mut edges = Vec::new();
    for i in 0..n {
        let s = format!("s{i:05}");
        nodes.push((s.clone(), r#"{"k":1}"#.into()));
        edges.push(("hub".into(), "L".into(), s.clone()));
        edges.push((s.clone(), "L".into(), format!("t{i:05}")));
        nodes.push((format!("t{i:05}"), r#"{"k":1}"#.into()));
    }
    bulk(&e, &nodes, &edges);
    let e = Arc::new(e);
    let stop = Arc::new(AtomicBool::new(false));
    let removed = Arc::new(AtomicUsize::new(0));
    let w = {
        let (e, stop, removed) = (e.clone(), stop.clone(), removed.clone());
        std::thread::spawn(move || {
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) && i < n {
                // remove from the back, then the front, so pages ahead and
                // behind the cursor both lose nodes
                let id = if i % 2 == 0 {
                    format!("s{:05}", n - 1 - i / 2)
                } else {
                    format!("t{:05}", i / 2)
                };
                e.graph_remove_node("g", &id).unwrap();
                removed.fetch_add(1, Ordering::Relaxed);
                i += 1;
            }
        })
    };
    let mut q = trav("hub", vec![hop(Way::Both, None); 2], Mode::Bfs);
    q.filter = Some(PropFilter {
        field: "k".into(),
        equals: j("1"),
    });
    let mut runs = 0;
    while removed.load(Ordering::Relaxed) < n && runs < 200 {
        let r = e
            .graph_traverse("g", &q)
            .expect("a walk racing removes failed");
        let mut seen = BTreeSet::new();
        for p in &r.paths {
            assert!(seen.insert(p.end().to_string()), "repeated {}", p.end());
            assert_eq!(p.nodes[0], "hub");
            assert_eq!(p.nodes.len(), p.steps.len() + 1);
        }
        assert!(r.visits <= q.limits.max_visits);
        runs += 1;
    }
    stop.store(true, Ordering::Relaxed);
    w.join().unwrap();
    // afterwards nothing removed may match
    let r = e.graph_traverse("g", &q).unwrap();
    for p in &r.paths {
        assert!(
            e.graph_node("g", p.end()).unwrap().is_some(),
            "{} gone",
            p.end()
        );
    }
}

#[test]
fn a_walk_never_blocks_a_writer_for_long() {
    let (_m, e) = db(10);
    let n = 60_000;
    let mut nodes = vec![("hub".to_string(), "{}".to_string())];
    let mut edges = Vec::new();
    for i in 0..n {
        let s = format!("s{i:06}");
        nodes.push((s.clone(), "{}".into()));
        edges.push(("hub".into(), "L".into(), s));
    }
    nodes.push(("w".into(), "{}".into()));
    bulk(&e, &nodes, &edges);
    let e = Arc::new(e);
    // time one walk alone first
    let q = trav("hub", vec![hop(Way::Out, None)], Mode::Bfs);
    let mut q2 = q.clone();
    q2.limits.max_visits = PAGE_ROWS;
    let t = Instant::now();
    e.graph_traverse("g", &q2).unwrap();
    let one_page = t.elapsed();
    let t = Instant::now();
    e.graph_traverse("g", &q).unwrap();
    let alone = t.elapsed();

    let done = Arc::new(AtomicBool::new(false));
    let walker = {
        let (e, done, q) = (e.clone(), done.clone(), q.clone());
        std::thread::spawn(move || {
            for _ in 0..3 {
                e.graph_traverse("g", &q).unwrap();
            }
            done.store(true, Ordering::Relaxed);
        })
    };
    let mut worst = Duration::ZERO;
    let mut writes = 0usize;
    while !done.load(Ordering::Relaxed) {
        let t = Instant::now();
        e.graph_add_node("g", "w", &j(&format!("{{\"n\":{writes}}}")))
            .unwrap();
        worst = worst.max(t.elapsed());
        writes += 1;
    }
    walker.join().unwrap();
    assert!(
        writes > 10,
        "only {writes} writes during three walks of {alone:?}"
    );
    // The lock is dropped between pages, so no write waits for a whole walk.
    // Anything tighter is wall-clock noise on a shared CI runner (a 129 ms
    // stall against a 330 ms walk failed a /4 bound on macOS).
    assert!(
        worst < alone,
        "a write waited {worst:?}; one page takes {one_page:?}, a walk {alone:?}"
    );
}

// ---- damage ----

fn put_raw(e: &Engine, key: &str, val: &str) {
    let mut b = WriteBatch::new();
    b.put(key, val);
    e.write_system(b).unwrap();
}

#[test]
fn damaged_edge_keys_are_errors_not_panics_or_skips() {
    let damaged = [
        "\0ge\0g\0hub\0L",                // no dst part
        "\0ge\0g\0hub\0L\0",              // empty dst
        "\0ge\0g\0hub\0L\0s00300\0extra", // extra part
        "\0ge\0g\0hub\0\0s00300",         // empty label
    ];
    for (i, bad) in damaged.iter().enumerate() {
        let (_m, e) = db(20 + i as u64);
        let mut nodes = vec![("hub".to_string(), "{}".to_string())];
        let mut edges = Vec::new();
        for k in 0..600 {
            let s = format!("s{k:05}");
            nodes.push((s.clone(), "{}".into()));
            edges.push(("hub".into(), "L".into(), s));
        }
        bulk(&e, &nodes, &edges);
        put_raw(&e, bad, "{}");
        for mode in [Mode::Bfs, Mode::KHop] {
            for way in [Way::Out, Way::Both] {
                let r = e.graph_traverse("g", &trav("hub", vec![hop(way, None)], mode));
                assert!(is_invalid_data(&r), "{bad:?} {mode:?} {way:?}: {r:?}");
            }
        }
        // one level further: reached from a node that's fine
        edge(&e, "root", "R", "hub");
        let r = e.graph_traverse("g", &trav("root", vec![hop(Way::Out, None); 2], Mode::Bfs));
        assert!(is_invalid_data(&r), "{bad:?} at depth 1: {r:?}");
    }
    // the In side too
    let (_m, e) = db(30);
    edge(&e, "a", "L", "hub");
    put_raw(&e, "\0gr\0g\0hub\0L", "");
    let r = e.graph_traverse("g", &trav("hub", vec![hop(Way::Both, None)], Mode::Bfs));
    assert!(is_invalid_data(&r), "{r:?}");
}

#[test]
fn damaged_ids_inside_edge_keys_are_invalid_data_not_caller_errors() {
    // the key parses, but the far id is one no caller could have written:
    // that's damage on disk, and should read as such, not as bad input
    let cases = [
        format!("\0ge\0g\0hub\0L\0{}", "x".repeat(MAX_ID_LEN + 1)),
        "\0ge\0g\0hub\0bad label!\0x".to_string(),
    ];
    let mut wrong = Vec::new();
    for (i, bad) in cases.iter().enumerate() {
        let (_m, e) = db(40 + i as u64);
        edge(&e, "hub", "L", "ok");
        put_raw(&e, bad, "{}");
        let mut q = trav("hub", vec![hop(Way::Out, None); 2], Mode::Bfs);
        q.filter = Some(PropFilter {
            field: "k".into(),
            equals: j("1"),
        });
        let r = e.graph_traverse("g", &q);
        if !is_invalid_data(&r) {
            wrong.push(format!("case {i}: {r:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
