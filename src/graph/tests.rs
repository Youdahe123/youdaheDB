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

// ---- neighbours (#98) ----

fn all(e: &Engine, g: &str, id: &str, dir: Dir, label: Option<&str>) -> Vec<Neighbour> {
    e.graph_neighbours(g, id, dir, label)
        .unwrap()
        .collect::<GraphResult<Vec<_>>>()
        .unwrap()
}

// every row, fetched `limit` rows (or `max_bytes`) at a time through the cursor
fn paged(
    e: &Engine,
    g: &str,
    id: &str,
    dir: Dir,
    label: Option<&str>,
    limit: usize,
    max_bytes: usize,
) -> Vec<Neighbour> {
    let mut out: Vec<Neighbour> = Vec::new();
    loop {
        let after = out.last().map(|n| (n.label.clone(), n.id.clone()));
        let page = e
            .graph_neighbours_page(
                g,
                id,
                dir,
                label,
                after.as_ref().map(|(l, i)| (l.as_str(), i.as_str())),
                limit,
                max_bytes,
            )
            .unwrap();
        if page.is_empty() {
            return out;
        }
        assert!(page.len() <= limit.max(1));
        out.extend(page);
    }
}

#[derive(Default)]
struct Model {
    nodes: BTreeMap<String, String>,
    edges: BTreeMap<(String, String, String), String>,
}

impl Model {
    fn neighbours(&self, id: &str, dir: Dir, label: Option<&str>) -> Vec<Neighbour> {
        let mut rows: Vec<Neighbour> = self
            .edges
            .iter()
            .filter(|((s, l, d), _)| {
                (match dir {
                    Dir::Out => s == id,
                    Dir::In => d == id,
                }) && label.is_none_or(|f| f == l)
            })
            .map(|((s, l, d), p)| Neighbour {
                label: l.clone(),
                id: if dir == Dir::Out {
                    d.clone()
                } else {
                    s.clone()
                },
                props: (dir == Dir::Out).then(|| j(p)),
            })
            .collect();
        rows.sort_by(|a, b| (&a.label, &a.id).cmp(&(&b.label, &b.id)));
        rows
    }
}

fn assert_matches(e: &Engine, m: &Model, ids: &[&str], labels: &[&str], when: &str) {
    for id in ids {
        assert_eq!(
            e.graph_node("g", id).unwrap().map(|v| v.to_json()),
            m.nodes.get(*id).cloned(),
            "{when}: node {id}"
        );
        for dir in [Dir::Out, Dir::In] {
            for label in std::iter::once(None).chain(labels.iter().map(|l| Some(*l))) {
                let want = m.neighbours(id, dir, label);
                assert_eq!(
                    all(e, "g", id, dir, label),
                    want,
                    "{when}: {id} {dir:?} {label:?}"
                );
                assert_eq!(
                    paged(e, "g", id, dir, label, 2, usize::MAX),
                    want,
                    "{when}: paged"
                );
            }
        }
    }
    assert_eq!(e.graph_check("g").unwrap(), Vec::<String>::new(), "{when}");
}

#[test]
fn model_test_across_flush_compaction_reopen_and_crash() {
    // ids that prefix each other, and labels that do too
    let ids = ["a", "ab", "a-", "b", "c", "é"];
    let labels = ["L", "LL", "M"];
    let m_env = Arc::new(MemEnv::new(21));
    let env: EnvRef = m_env.clone();
    let mut e = Engine::open_with_env(&env, "db").unwrap();
    let mut m = Model::default();
    let mut r = Rng(0x2545_f491_4f6c_dd1d);
    let mut most_edges = 0;
    for step in 0..400 {
        let (a, b, l) = (r.pick(&ids), r.pick(&ids), r.pick(&labels));
        let p = format!(r#"{{"n":{}}}"#, r.next() % 1000);
        match r.next() % 20 {
            0..=3 => {
                e.graph_add_node("g", a, &j(&p)).unwrap();
                m.nodes.insert(a.into(), p);
            }
            4 => {
                let had = e.graph_remove_node("g", a).unwrap();
                assert_eq!(had, m.nodes.remove(a).is_some());
                m.edges.retain(|(s, _, d), _| s != a && d != a);
            }
            5..=6 => {
                let had = e.graph_remove_edge("g", a, l, b).unwrap();
                assert_eq!(
                    had,
                    m.edges.remove(&(a.into(), l.into(), b.into())).is_some()
                );
            }
            7..=14 => match e.graph_add_edge("g", a, l, b, &j(&p)) {
                Ok(()) => {
                    assert!(m.nodes.contains_key(a) && m.nodes.contains_key(b));
                    m.edges.insert((a.into(), l.into(), b.into()), p);
                }
                Err(GraphError::NotFound(_)) => {
                    assert!(!m.nodes.contains_key(a) || !m.nodes.contains_key(b));
                }
                Err(x) => panic!("{x}"),
            },
            15 => e.flush().unwrap(),
            16 => e.compact().unwrap(),
            17 => {
                drop(e);
                e = Engine::open_with_env(&env, "db").unwrap();
            }
            // power loss: every acked write was synced, so all of it is back
            18 => {
                drop(e);
                m_env.crash();
                e = Engine::open_with_env(&env, "db").unwrap();
            }
            _ => {}
        }
        most_edges = most_edges.max(m.edges.len());
        if step % 25 == 0 {
            assert_matches(&e, &m, &ids, &labels, &format!("step {step}"));
        }
    }
    assert_matches(&e, &m, &ids, &labels, "end");
    // a run that never built much of a graph would prove little
    assert!(most_edges >= 15, "the graph peaked at {most_edges} edges");
}

fn star(e: &Engine) {
    for id in ["hub", "a", "ab", "b"] {
        e.graph_add_node("g", id, &empty()).unwrap();
    }
    for (l, d) in [
        ("A", "a"),
        ("A", "ab"),
        ("A", "b"),
        ("B", "a"),
        ("C", "hub"),
        ("C", "b"),
    ] {
        e.graph_add_edge("g", "hub", l, d, &j(r#"{"w":"xxxxxxxxxx"}"#))
            .unwrap();
    }
}

#[test]
fn pages_meet_at_every_cursor() {
    let (_m, e) = db(22);
    star(&e);
    let want = all(&e, "g", "hub", Dir::Out, None);
    assert_eq!(want.len(), 6);
    for limit in 1..=7 {
        assert_eq!(
            paged(&e, "g", "hub", Dir::Out, None, limit, usize::MAX),
            want
        );
        assert_eq!(
            paged(&e, "g", "hub", Dir::Out, Some("A"), limit, usize::MAX),
            all(&e, "g", "hub", Dir::Out, Some("A"))
        );
    }
    // a cursor on the last row of label A: the next page starts at B
    let page = e
        .graph_neighbours_page("g", "hub", Dir::Out, None, Some(("A", "b")), 1, usize::MAX)
        .unwrap();
    assert_eq!((page[0].label.as_str(), page[0].id.as_str()), ("B", "a"));
    // one byte of budget: every page still holds one row
    assert_eq!(paged(&e, "g", "hub", Dir::Out, None, 100, 1), want);
    // the self-loop shows up both ways
    assert_eq!(all(&e, "g", "hub", Dir::In, None).len(), 1);
}

#[test]
fn a_bad_cursor_is_refused_not_followed() {
    let (_m, e) = db(23);
    star(&e);
    // a cursor in another label would start the scan before the filter's
    // prefix and return labels in between
    let r = e.graph_neighbours_page(
        "g",
        "hub",
        Dir::Out,
        Some("C"),
        Some(("A", "a")),
        10,
        usize::MAX,
    );
    assert!(matches!(r, Err(GraphError::Invalid(_))), "{r:?}");
    for after in [("A", "a\0zzz"), ("A\0", "a"), ("", "a"), ("A", "")] {
        let r = e.graph_neighbours_page("g", "hub", Dir::Out, None, Some(after), 10, usize::MAX);
        assert!(matches!(r, Err(GraphError::Invalid(_))), "{after:?}: {r:?}");
    }
}

#[test]
fn a_damaged_edge_key_is_an_error_not_a_panic() {
    let (_m, e) = db(24);
    e.graph_add_node("g", "a", &empty()).unwrap();
    // under a's outgoing prefix, but with no dst part
    let mut b = WriteBatch::new();
    b.put(&format!("{OUT}g\0a\0L"), "{}");
    e.write_system(b).unwrap();
    let r: GraphResult<Vec<_>> = e
        .graph_neighbours("g", "a", Dir::Out, None)
        .unwrap()
        .collect();
    match r {
        Err(GraphError::Io(x)) => assert_eq!(x.kind(), io::ErrorKind::InvalidData),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_writer_goes_on_while_neighbours_is_mid_way() {
    let (_m, e) = db(25);
    e.graph_add_node("g", "hub", &empty()).unwrap();
    for i in 0..(PAGE_ROWS * 2 + 5) {
        let id = format!("n{i:04}");
        e.graph_add_node("g", &id, &empty()).unwrap();
        e.graph_add_edge("g", "hub", "L", &id, &empty()).unwrap();
    }
    let mut it = e.graph_neighbours("g", "hub", Dir::Out, None).unwrap();
    assert_eq!(it.next().unwrap().unwrap().id, "n0000");
    // a write from another thread must not wait for the iterator
    let (tx, rx) = std::sync::mpsc::channel();
    let w = e.clone();
    std::thread::spawn(move || {
        w.graph_add_node("g", "zzz", &empty()).unwrap();
        w.graph_add_edge("g", "hub", "L", "zzz", &empty()).unwrap();
        tx.send(()).unwrap();
    });
    rx.recv_timeout(std::time::Duration::from_secs(10))
        .expect("the writer was blocked by an open iterator");
    // ahead of the cursor, so it's seen
    let rest: Vec<_> = it.map(|n| n.unwrap().id).collect();
    assert_eq!(rest.len(), PAGE_ROWS * 2 + 5);
    assert_eq!(rest.last().unwrap(), "zzz");
}

#[test]
fn row_budget_matches_the_wire() {
    assert_eq!(super::ROW_OVERHEAD, crate::wire::ROW_OVERHEAD);
}

#[test]
fn graphs_and_nodes_page() {
    let (_m, e) = db(26);
    for g in ["a", "b", "c", "c-", "c2"] {
        e.graph_add_node(g, "x", &empty()).unwrap();
    }
    assert_eq!(e.graphs_after(None, 2).unwrap(), ["a", "b"]);
    assert_eq!(e.graphs_after(Some("b"), 10).unwrap(), ["c", "c-", "c2"]);
    assert_eq!(
        e.graphs_after(Some("c2"), 10).unwrap(),
        Vec::<String>::new()
    );
    for id in ["n", "n\u{1}", "na", "o"] {
        e.graph_add_node("g", id, &j(r#"{"k":1}"#)).unwrap();
    }
    let mut got = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = e
            .graph_nodes_page("g", after.as_deref(), 1, usize::MAX)
            .unwrap();
        let Some((id, v)) = page.into_iter().next() else {
            break;
        };
        assert_eq!(v.to_json(), r#"{"k":1}"#);
        after = Some(id.clone());
        got.push(id);
    }
    assert_eq!(got, ["n", "n\u{1}", "na", "o"]);
    // another graph's nodes stay out
    assert_eq!(
        e.graph_nodes_page("c", None, 10, usize::MAX).unwrap().len(),
        1
    );
}

#[test]
fn a_page_stops_before_a_row_that_would_overflow_it() {
    let (_m, e) = db(27);
    e.graph_add_node("g", "s", &empty()).unwrap();
    for d in ["a", "b", "c"] {
        e.graph_add_node("g", d, &empty()).unwrap();
        e.graph_add_edge("g", "s", "L", d, &j(r#"{"pad":"xxxxxxxxxxxxxxxxxxxx"}"#))
            .unwrap();
    }
    let one = row_bytes("L", "a", r#"{"pad":"xxxxxxxxxxxxxxxxxxxx"}"#);
    // room for two rows and most of a third: two, never three
    let (rows, bytes, more) = e
        .graph_neighbour_rows("g", "s", Dir::Out, None, None, 10, 3 * one - 1)
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(bytes, 2 * one);
    assert!(more, "the third row is still there");
    // the limit ends a page with `more` too, and the last page without it
    let (rows, _, more) = e
        .graph_neighbour_rows("g", "s", Dir::Out, None, None, 3, usize::MAX)
        .unwrap();
    assert_eq!((rows.len(), more), (3, false));
    let (rows, _, more) = e
        .graph_neighbour_rows("g", "s", Dir::Out, None, None, 2, usize::MAX)
        .unwrap();
    assert_eq!((rows.len(), more), (2, true));
}
