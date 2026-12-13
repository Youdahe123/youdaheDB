#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use super::*;
use crate::env::dying::{Dying, DyingEnv};
use crate::env::{EnvRef, MemEnv};
use std::collections::BTreeMap;
use std::sync::Arc;

fn db(seed: u64) -> (Arc<MemEnv>, Engine) {
    let m = Arc::new(MemEnv::new(seed));
    let env: EnvRef = m.clone();
    let e = Engine::open_with_env(&env, "db").unwrap();
    (m, e)
}

fn j(s: &str) -> Value {
    json::parse(s, Limits::default()).unwrap()
}

fn empty() -> Value {
    j("{}")
}

// xorshift: deterministic, no RandomState
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[(self.next() % xs.len() as u64) as usize]
    }
}

fn out_edges(e: &Engine, g: &str, id: &str) -> Vec<Edge> {
    e.keys_in(&out_prefix(g, id))
        .unwrap()
        .iter()
        .map(|k| parse_out(g, k).unwrap())
        .collect()
}

fn in_edges(e: &Engine, g: &str, id: &str) -> Vec<Edge> {
    e.keys_in(&in_prefix(g, id))
        .unwrap()
        .iter()
        .map(|k| parse_in(g, k).unwrap())
        .collect()
}

fn edge(src: &str, label: &str, dst: &str) -> Edge {
    Edge {
        src: src.into(),
        label: label.into(),
        dst: dst.into(),
    }
}

#[test]
fn keys_round_trip() {
    let o = out_key("g", "a b/c", "FOLLOWS", "ü");
    assert_eq!(parse_out("g", &o), Some(edge("a b/c", "FOLLOWS", "ü")));
    let i = in_key("g", "ü", "FOLLOWS", "a b/c");
    assert_eq!(parse_in("g", &i), Some(edge("a b/c", "FOLLOWS", "ü")));
    assert_eq!(parse_node("g", &node_key("g", "x/y")), Some("x/y"));
    // another graph's keys, or another kind's, don't parse
    assert_eq!(parse_out("g2", &o), None);
    assert_eq!(parse_in("g", &o), None);
    assert_eq!(parse_node("g", &o), None);
    // every key is reserved
    for k in [&o, &i, &node_key("g", "x"), &graph_key("g")] {
        assert!(crate::engine::is_system_key(k));
    }
}

#[test]
fn key_order_is_label_then_dst() {
    // short ids that prefix each other are the case NUL separators must get
    // right: "a" < "a-" < "ab"
    let ids = ["a", "ab", "a-", "b", "Z", "a\u{1}", "é", "aa"];
    let labels = ["L", "LL", "K", "L-", "l"];
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let mut keys = BTreeMap::new();
    for _ in 0..500 {
        let (s, l, d) = (r.pick(&ids), r.pick(&labels), r.pick(&ids));
        keys.insert(out_key("g", s, l, d), (s, l, d));
    }
    let in_key_order: Vec<_> = keys.values().copied().collect();
    let mut tuple_order = in_key_order.clone();
    tuple_order.sort();
    assert_eq!(in_key_order, tuple_order);
}

#[test]
fn prefixes_hold_one_node_of_one_graph() {
    let (_m, e) = db(1);
    for g in ["g", "g2"] {
        for id in ["a", "ab", "b"] {
            e.graph_add_node(g, id, &empty()).unwrap();
        }
    }
    e.graph_add_edge("g", "a", "X", "b", &empty()).unwrap();
    e.graph_add_edge("g", "ab", "X", "b", &empty()).unwrap();
    e.graph_add_edge("g2", "a", "X", "a", &empty()).unwrap();
    assert_eq!(out_edges(&e, "g", "a"), vec![edge("a", "X", "b")]);
    assert_eq!(out_edges(&e, "g", "ab"), vec![edge("ab", "X", "b")]);
    assert_eq!(
        in_edges(&e, "g", "b"),
        vec![edge("a", "X", "b"), edge("ab", "X", "b")]
    );
    assert_eq!(out_edges(&e, "g2", "a"), vec![edge("a", "X", "a")]);
    assert_eq!(e.graphs().unwrap(), vec!["g", "g2"]);
}

#[test]
fn outgoing_scan_is_sorted_by_label_then_dst() {
    let (_m, e) = db(2);
    for id in ["src", "a", "b", "c"] {
        e.graph_add_node("g", id, &empty()).unwrap();
    }
    for (l, d) in [
        ("LIKES", "b"),
        ("FOLLOWS", "c"),
        ("LIKES", "a"),
        ("FOLLOWS", "a"),
    ] {
        e.graph_add_edge("g", "src", l, d, &empty()).unwrap();
    }
    assert_eq!(
        out_edges(&e, "g", "src"),
        vec![
            edge("src", "FOLLOWS", "a"),
            edge("src", "FOLLOWS", "c"),
            edge("src", "LIKES", "a"),
            edge("src", "LIKES", "b"),
        ]
    );
}

#[test]
fn nodes_and_edges() {
    let (_m, e) = db(3);
    e.graph_add_node("g", "ada", &j(r#"{"age":36}"#)).unwrap();
    // add_node on an existing id replaces its properties
    e.graph_add_node("g", "ada", &j(r#"{"age":37}"#)).unwrap();
    assert_eq!(
        e.graph_node("g", "ada").unwrap().unwrap().to_json(),
        r#"{"age":37}"#
    );
    assert!(e.graph_node("g", "bob").unwrap().is_none());
    // an edge needs both nodes, and writes nothing without them
    match e.graph_add_edge("g", "ada", "KNOWS", "bob", &empty()) {
        Err(GraphError::NotFound(id)) => assert_eq!(id, "bob"),
        other => panic!("{other:?}"),
    }
    assert!(out_edges(&e, "g", "ada").is_empty());
    e.graph_add_node("g", "bob", &empty()).unwrap();
    e.graph_add_edge("g", "ada", "KNOWS", "bob", &j(r#"{"since":2020}"#))
        .unwrap();
    assert_eq!(
        e.get_system(&out_key("g", "ada", "KNOWS", "bob"))
            .unwrap()
            .unwrap(),
        r#"{"since":2020}"#
    );
    assert!(e.graph_remove_edge("g", "ada", "KNOWS", "bob").unwrap());
    assert!(!e.graph_remove_edge("g", "ada", "KNOWS", "bob").unwrap());
    assert!(e.graph_check("g").unwrap().is_empty());
    assert!(!e.graph_remove_node("g", "nobody").unwrap());
}

#[test]
fn bad_input_is_refused() {
    let (_m, e) = db(4);
    let bad = [
        e.graph_add_node("", "a", &empty()),
        e.graph_add_node("g/h", "a", &empty()),
        e.graph_add_node("g", "", &empty()),
        e.graph_add_node("g", "a\0b", &empty()),
        e.graph_add_node("g", &"x".repeat(MAX_ID_LEN + 1), &empty()),
        e.graph_add_node("g", "a", &j("[1]")),
        e.graph_add_edge("g", "a", "has space", "a", &empty()),
        e.graph_add_edge("g", "a", "", "a", &empty()),
    ];
    for r in bad {
        assert!(matches!(r, Err(GraphError::Invalid(_))), "{r:?}");
    }
    assert!(e.graphs().unwrap().is_empty());
}

#[test]
fn removing_a_node_removes_every_edge_naming_it() {
    let (_m, e) = db(5);
    for id in ["hub", "a", "b", "c"] {
        e.graph_add_node("g", id, &empty()).unwrap();
    }
    e.graph_add_edge("g", "hub", "X", "a", &empty()).unwrap();
    e.graph_add_edge("g", "hub", "Y", "b", &empty()).unwrap();
    e.graph_add_edge("g", "c", "X", "hub", &empty()).unwrap();
    e.graph_add_edge("g", "hub", "SELF", "hub", &empty())
        .unwrap();
    e.graph_add_edge("g", "a", "X", "b", &empty()).unwrap();
    assert!(e.graph_remove_node("g", "hub").unwrap());
    assert!(e.graph_node("g", "hub").unwrap().is_none());
    for id in ["hub", "a", "b", "c"] {
        let named = |x: &Edge| x.src == "hub" || x.dst == "hub";
        assert!(!out_edges(&e, "g", id).iter().any(named));
        assert!(!in_edges(&e, "g", id).iter().any(named));
    }
    // the edge between two other nodes stays
    assert_eq!(out_edges(&e, "g", "a"), vec![edge("a", "X", "b")]);
    assert!(e.graph_check("g").unwrap().is_empty());
}

#[test]
fn a_self_loop_cascade_deletes_its_two_keys_once() {
    let (_m, e) = db(6);
    e.graph_add_node("g", "me", &empty()).unwrap();
    e.graph_add_edge("g", "me", "L", "me", &empty()).unwrap();
    assert!(e.graph_remove_node("g", "me").unwrap());
    assert!(e.keys_in(&format!("{OUT}g\0")).unwrap().is_empty());
    assert!(e.keys_in(&format!("{IN}g\0")).unwrap().is_empty());
    assert!(e.graph_check("g").unwrap().is_empty());
}

#[test]
fn survives_flush_compaction_and_reopen() {
    let m = Arc::new(MemEnv::new(7));
    let env: EnvRef = m.clone();
    let mut r = Rng(7);
    let ids = ["a", "b", "c", "d", "e", "f"];
    {
        let e = Engine::open_with_env(&env, "db").unwrap();
        for round in 0..6 {
            for _ in 0..60 {
                let (s, d) = (r.pick(&ids), r.pick(&ids));
                match r.next() % 5 {
                    0 => {
                        e.graph_remove_node("g", s).unwrap();
                    }
                    1 => {
                        e.graph_remove_edge("g", s, "L", d).unwrap();
                    }
                    2 => e.graph_add_node("g", s, &empty()).unwrap(),
                    _ => match e.graph_add_edge("g", s, "L", d, &empty()) {
                        Ok(()) | Err(GraphError::NotFound(_)) => {}
                        Err(x) => panic!("{x}"),
                    },
                }
            }
            if round % 2 == 0 {
                e.flush().unwrap();
            } else {
                e.compact().unwrap();
            }
            assert_eq!(e.graph_check("g").unwrap(), Vec::<String>::new());
        }
    }
    let e = Engine::open_with_env(&env, "db").unwrap();
    assert_eq!(e.graph_check("g").unwrap(), Vec::<String>::new());
}

#[test]
fn concurrent_removes_and_adds_leave_no_dangling_edge() {
    let (_m, e) = db(8);
    let ids = ["hub", "a", "b", "c", "d"];
    for id in ids {
        e.graph_add_node("g", id, &empty()).unwrap();
    }
    std::thread::scope(|s| {
        for t in 0..6u64 {
            let e = e.clone();
            s.spawn(move || {
                let mut r = Rng(t + 11);
                for _ in 0..200 {
                    let (a, b) = (r.pick(&ids), r.pick(&ids));
                    match r.next() % 4 {
                        0 => {
                            e.graph_remove_node("g", a).unwrap();
                        }
                        1 => e.graph_add_node("g", a, &empty()).unwrap(),
                        // edges both ways, so pairs lock in both orders
                        _ => match e.graph_add_edge("g", a, "L", b, &empty()) {
                            Ok(()) | Err(GraphError::NotFound(_)) => {}
                            Err(x) => panic!("{x}"),
                        },
                    }
                }
            });
        }
    });
    assert_eq!(e.graph_check("g").unwrap(), Vec::<String>::new());
}

#[test]
fn graph_writes_go_on_while_every_document_stripe_is_held() {
    let (_m, e) = db(9);
    let held = e.doc_locks().all_stripes();
    // with shared stripes this would block forever
    e.graph_add_node("g", "a", &empty()).unwrap();
    e.graph_add_edge("g", "a", "L", "a", &empty()).unwrap();
    assert!(e.graph_remove_node("g", "a").unwrap());
    drop(held);
}

// the cascade's log size for a hub with `n` edges whose other ends have
// ids of `id_len` bytes
fn cascade_body(n: usize, id_len: usize) -> usize {
    let mut b = WriteBatch::new();
    for i in 0..n {
        let d = format!("{i:0id_len$}");
        b.delete(&out_key("g", "hub", "L", &d));
        b.delete(&in_key("g", &d, "L", "hub"));
    }
    b.delete(&node_key("g", "hub"));
    b.body()
}

fn hub_with(e: &Engine, n: usize, id_len: usize) {
    e.graph_add_node("g", "hub", &empty()).unwrap();
    // the other ends' node keys aren't needed for the size check; write the
    // edges raw, in batches well under the limit
    let mut b = WriteBatch::new();
    for i in 0..n {
        let d = format!("{i:0id_len$}");
        b.put(&out_key("g", "hub", "L", &d), "{}")
            .put(&in_key("g", &d, "L", "hub"), "");
        if b.len() >= 4000 {
            e.write_system(std::mem::take(&mut b)).unwrap();
        }
    }
    e.write_system(b).unwrap();
}

#[test]
fn a_cascade_at_the_batch_limit_commits_and_one_past_it_is_refused() {
    let id_len = 500;
    let per_edge = cascade_body(2, id_len) - cascade_body(1, id_len);
    let base = cascade_body(0, id_len);
    let fits = (crate::record::MAX_BATCH_BODY - base) / per_edge;
    assert!(cascade_body(fits, id_len) <= crate::record::MAX_BATCH_BODY);
    assert!(cascade_body(fits + 1, id_len) > crate::record::MAX_BATCH_BODY);

    let (_m, e) = db(10);
    hub_with(&e, fits + 1, id_len);
    match e.graph_remove_node("g", "hub") {
        Err(GraphError::TooLarge(n)) => assert_eq!(n, fits + 1),
        other => panic!("{other:?}"),
    }
    // refused whole: the node and every edge are still there
    assert!(e.graph_node("g", "hub").unwrap().is_some());
    assert_eq!(e.keys_in(&out_prefix("g", "hub")).unwrap().len(), fits + 1);

    let (_m, e) = db(11);
    hub_with(&e, fits, id_len);
    assert!(e.graph_remove_node("g", "hub").unwrap());
    assert!(e.keys_in(&format!("{OUT}g\0")).unwrap().is_empty());
    assert!(e.keys_in(&format!("{IN}g\0")).unwrap().is_empty());
}

// every graph key and value, for comparing whole states
fn snapshot(e: &Engine) -> Vec<(String, String)> {
    let scan = e.scan_range_system(Some("\0g"), Some("\0h")).unwrap();
    let rows = scan
        .iter()
        .unwrap()
        .collect::<io::Result<Vec<_>>>()
        .unwrap();
    rows
}

enum Op {
    Node(&'static str),
    Edge(&'static str, &'static str, &'static str),
    RmEdge(&'static str, &'static str, &'static str),
    RmNode(&'static str),
}

fn run(e: &Engine, op: &Op) -> GraphResult<()> {
    match *op {
        Op::Node(id) => e.graph_add_node("g", id, &j(r#"{"v":1}"#)),
        Op::Edge(s, l, d) => e.graph_add_edge("g", s, l, d, &empty()),
        Op::RmEdge(s, l, d) => e.graph_remove_edge("g", s, l, d).map(|_| ()),
        Op::RmNode(id) => e.graph_remove_node("g", id).map(|_| ()),
    }
}

#[test]
fn a_crash_at_any_point_leaves_no_half_edge() {
    use Op::*;
    let ops = [
        Node("a"),
        Node("b"),
        Node("c"),
        Edge("a", "X", "b"),
        Edge("b", "X", "c"),
        Edge("c", "Y", "a"),
        Edge("b", "SELF", "b"),
        RmEdge("a", "X", "b"),
        Edge("a", "Z", "b"),
        RmNode("b"),
        Node("b"),
        Edge("c", "X", "b"),
    ];
    let mut states = Vec::new();
    {
        let (_m, e) = db(12);
        states.push(snapshot(&e));
        for op in &ops {
            run(&e, op).unwrap();
            states.push(snapshot(&e));
        }
    }
    for budget in 0..600u64 {
        let m = Arc::new(MemEnv::new(12));
        let dying = Dying::new(&m, budget);
        let env: EnvRef = Arc::new(DyingEnv(dying.clone()));
        let mut done = 0;
        if let Ok(e) = Engine::open_with_env(&env, "db") {
            for op in &ops {
                if run(&e, op).is_err() {
                    break;
                }
                done += 1;
            }
        }
        let finished = done == ops.len();
        let menv: EnvRef = m.clone();
        let e = Engine::open_with_env(&menv, "db").unwrap();
        assert_eq!(
            e.graph_check("g").unwrap(),
            Vec::<String>::new(),
            "budget {budget}"
        );
        let got = snapshot(&e);
        let ok = got == states[done] || (!finished && got == states[done + 1]);
        assert!(ok, "budget {budget}, {done} acked: {got:?}");
        if finished {
            return;
        }
    }
    panic!("the workload never ran to completion: raise the budget");
}
