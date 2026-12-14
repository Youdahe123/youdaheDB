#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! QA: adversarial tests for graph neighbours, paging and graph_edge (#98),
//! public API only.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use youdaheDB::graph::{
    Dir, GraphError, Neighbour, MAX_ID_LEN, MAX_NAME_LEN, PAGE_BYTES, PAGE_ROWS,
};
use youdaheDB::json::{self, Limits, Value};
use youdaheDB::Engine;

static SEQ: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "youdahedb-qa-graphnb-{}-{tag}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn s(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn j(s: &str) -> Value {
    json::parse(s, Limits::default()).unwrap()
}

fn e0() -> Value {
    j("{}")
}

fn all(db: &Engine, g: &str, id: &str, dir: Dir, label: Option<&str>) -> Vec<Neighbour> {
    db.graph_neighbours(g, id, dir, label)
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn pairs(v: &[Neighbour]) -> Vec<(String, String)> {
    v.iter().map(|n| (n.label.clone(), n.id.clone())).collect()
}

fn page(
    db: &Engine,
    id: &str,
    dir: Dir,
    label: Option<&str>,
    after: Option<(&str, &str)>,
    limit: usize,
    max_bytes: usize,
) -> Vec<(String, String)> {
    pairs(
        &db.graph_neighbours_page("g", id, dir, label, after, limit, max_bytes)
            .unwrap(),
    )
}

fn p(l: &str, i: &str) -> (String, String) {
    (l.to_string(), i.to_string())
}

#[test]
fn cursor_edge_cases_and_prefix_ids() {
    let d = TestDir::new("cursor");
    let db = Engine::open(d.s()).unwrap();
    let ids = ["a", "a\u{1}", "a\u{1}b", "ab", "b", "\u{1}", "é", "日本"];
    db.graph_add_node("g", "src", &e0()).unwrap();
    for id in ids {
        db.graph_add_node("g", id, &e0()).unwrap();
        db.graph_add_edge("g", "src", "L", id, &e0()).unwrap();
        // the node "a" must not pick up edges of node "a\u{1}" or "ab"
        db.graph_add_edge("g", id, "L", "src", &e0()).unwrap();
    }
    let mut want: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
    want.sort();
    let got = all(&db, "g", "src", Dir::Out, None);
    assert_eq!(got.iter().map(|n| n.id.clone()).collect::<Vec<_>>(), want);

    // prefix ids: each node sees exactly its own one outgoing edge
    for id in ids {
        let o = pairs(&all(&db, "g", id, Dir::Out, None));
        assert_eq!(o, vec![p("L", "src")], "out of {id:?}");
        let i = pairs(&all(&db, "g", id, Dir::In, None));
        assert_eq!(i, vec![p("L", "src")], "in of {id:?}");
    }

    // walking one row at a time via the cursor gives the same list
    let mut after: Option<(String, String)> = None;
    let mut walked = Vec::new();
    loop {
        let a = after.as_ref().map(|(l, i)| (l.as_str(), i.as_str()));
        let r = page(&db, "src", Dir::Out, Some("L"), a, 1, usize::MAX);
        if r.is_empty() {
            break;
        }
        assert_eq!(r.len(), 1);
        walked.push(r[0].1.clone());
        after = Some(r[0].clone());
    }
    assert_eq!(walked, want);

    // cursor "a" must skip "a" but keep "a\u{1}" and "ab"
    let r = page(
        &db,
        "src",
        Dir::Out,
        None,
        Some(("L", "a")),
        100,
        usize::MAX,
    );
    assert_eq!(r[0], p("L", "a\u{1}"));
    assert!(!r.contains(&p("L", "a")));

    // cursor past the last row
    let last = want.last().unwrap().clone();
    assert!(page(
        &db,
        "src",
        Dir::Out,
        None,
        Some(("L", &last)),
        10,
        usize::MAX
    )
    .is_empty());
    assert!(page(
        &db,
        "src",
        Dir::Out,
        None,
        Some(("ZZ", "x")),
        10,
        usize::MAX
    )
    .is_empty());

    // cursor naming a nonexistent edge: resumes at the next key after it
    let r = page(
        &db,
        "src",
        Dir::Out,
        None,
        Some(("L", "aa")),
        100,
        usize::MAX,
    );
    assert_eq!(r[0], p("L", "ab"));
    // a cursor label sorting before every label returns everything
    let r = page(
        &db,
        "src",
        Dir::Out,
        None,
        Some(("A", "zzz")),
        100,
        usize::MAX,
    );
    assert_eq!(r.len(), want.len());

    // max-length id and label in the cursor are accepted
    let long_id = "x".repeat(MAX_ID_LEN);
    let long_label = "Z".repeat(MAX_NAME_LEN);
    assert!(page(
        &db,
        "src",
        Dir::Out,
        None,
        Some((&long_label, &long_id)),
        10,
        usize::MAX
    )
    .is_empty());
    // one past either limit is rejected as Invalid, not a panic or I/O error
    let too_long = "x".repeat(MAX_ID_LEN + 1);
    assert!(matches!(
        db.graph_neighbours_page("g", "src", Dir::Out, None, Some(("L", &too_long)), 1, 1),
        Err(GraphError::Invalid(_))
    ));
    let bad_label = "Z".repeat(MAX_NAME_LEN + 1);
    assert!(matches!(
        db.graph_neighbours_page("g", "src", Dir::Out, None, Some((&bad_label, "a")), 1, 1),
        Err(GraphError::Invalid(_))
    ));
    for bad in ["", "a\0b"] {
        assert!(matches!(
            db.graph_neighbours_page("g", "src", Dir::Out, None, Some(("L", bad)), 1, 1),
            Err(GraphError::Invalid(_))
        ));
    }
    for bad in ["", "L\0", "a/b", "../x", "L L"] {
        assert!(matches!(
            db.graph_neighbours_page("g", "src", Dir::Out, None, Some((bad, "a")), 1, 1),
            Err(GraphError::Invalid(_))
        ));
    }
    // cursor label must match the filter
    assert!(matches!(
        db.graph_neighbours_page("g", "src", Dir::Out, Some("L"), Some(("M", "a")), 1, 1),
        Err(GraphError::Invalid(_))
    ));
}

#[test]
fn limit_zero_and_max_bytes_zero_return_one_row() {
    let d = TestDir::new("zero");
    let db = Engine::open(d.s()).unwrap();
    for id in ["s", "a", "b", "c"] {
        db.graph_add_node("g", id, &e0()).unwrap();
    }
    for id in ["a", "b", "c"] {
        db.graph_add_edge("g", "s", "L", id, &e0()).unwrap();
    }
    assert_eq!(
        page(&db, "s", Dir::Out, None, None, 0, usize::MAX),
        vec![p("L", "a")]
    );
    assert_eq!(
        page(&db, "s", Dir::Out, None, None, 100, 0),
        vec![p("L", "a")]
    );
    assert_eq!(
        page(&db, "s", Dir::In, None, None, 0, 0),
        Vec::<(String, String)>::new()
    );
    assert_eq!(page(&db, "a", Dir::In, None, None, 0, 0), vec![p("L", "s")]);
    assert_eq!(
        page(&db, "s", Dir::Out, None, None, usize::MAX, usize::MAX).len(),
        3
    );
}

#[test]
fn props_larger_than_a_page() {
    let d = TestDir::new("big");
    let db = Engine::open(d.s()).unwrap();
    for id in ["s", "a", "b", "c"] {
        db.graph_add_node("g", id, &e0()).unwrap();
    }
    let big = Value::Object(vec![(
        "blob".to_string(),
        Value::String("x".repeat(PAGE_BYTES + PAGE_BYTES / 2)),
    )]);
    db.graph_add_edge("g", "s", "L", "a", &big).unwrap();
    db.graph_add_edge("g", "s", "L", "b", &big).unwrap();
    db.graph_add_edge("g", "s", "L", "c", &e0()).unwrap();
    let r = db
        .graph_neighbours_page("g", "s", Dir::Out, None, None, PAGE_ROWS, PAGE_BYTES)
        .unwrap();
    assert_eq!(r.len(), 1, "an oversized row ends the page alone");
    assert_eq!(r[0].props.as_ref(), Some(&big));
    let got = all(&db, "g", "s", Dir::Out, None);
    assert_eq!(pairs(&got), vec![p("L", "a"), p("L", "b"), p("L", "c")]);
    assert_eq!(got[1].props.as_ref(), Some(&big));
    assert_eq!(db.graph_edge("g", "s", "L", "b").unwrap(), Some(big));
}

#[test]
fn missing_node_and_graph_are_empty() {
    let d = TestDir::new("missing");
    let db = Engine::open(d.s()).unwrap();
    assert!(all(&db, "nograph", "x", Dir::Out, None).is_empty());
    assert!(all(&db, "nograph", "x", Dir::In, Some("L")).is_empty());
    db.graph_add_node("g", "a", &e0()).unwrap();
    assert!(all(&db, "g", "nobody", Dir::Out, None).is_empty());
    assert!(all(&db, "g", "a", Dir::In, None).is_empty());
    assert_eq!(db.graph_edge("g", "a", "L", "a").unwrap(), None);
    assert_eq!(db.graph_edge("nograph", "a", "L", "a").unwrap(), None);
    // bad names fail up front, not lazily in the iterator
    assert!(matches!(
        db.graph_neighbours("g/x", "a", Dir::Out, None),
        Err(GraphError::Invalid(_))
    ));
    assert!(matches!(
        db.graph_neighbours("g", "", Dir::Out, None),
        Err(GraphError::Invalid(_))
    ));
    assert!(matches!(
        db.graph_neighbours("g", "a", Dir::Out, Some("")),
        Err(GraphError::Invalid(_))
    ));
    assert!(matches!(
        db.graph_edge("g", "a", "L\0", "a"),
        Err(GraphError::Invalid(_))
    ));
    assert!(matches!(
        db.graph_edge("g", "a\0", "L", "a"),
        Err(GraphError::Invalid(_))
    ));
}

#[test]
fn label_filter_isolation_and_in_props() {
    let d = TestDir::new("labels");
    let db = Engine::open(d.s()).unwrap();
    for id in ["s", "a", "b"] {
        db.graph_add_node("g", id, &e0()).unwrap();
    }
    db.graph_add_edge("g", "s", "L", "a", &j(r#"{"w":1}"#))
        .unwrap();
    db.graph_add_edge("g", "s", "LL", "a", &j(r#"{"w":2}"#))
        .unwrap();
    db.graph_add_edge("g", "s", "L", "b", &j(r#"{"w":3}"#))
        .unwrap();
    db.graph_add_edge("g", "s", "l", "b", &e0()).unwrap();
    db.graph_add_edge("g", "s", "L-", "b", &e0()).unwrap();

    assert_eq!(
        pairs(&all(&db, "g", "s", Dir::Out, Some("L"))),
        vec![p("L", "a"), p("L", "b")]
    );
    assert_eq!(
        pairs(&all(&db, "g", "s", Dir::Out, Some("LL"))),
        vec![p("LL", "a")]
    );
    assert_eq!(
        pairs(&all(&db, "g", "s", Dir::Out, Some("l"))),
        vec![p("l", "b")]
    );
    assert!(all(&db, "g", "s", Dir::Out, Some("X")).is_empty());
    assert_eq!(
        pairs(&all(&db, "g", "s", Dir::Out, None)),
        vec![
            p("L", "a"),
            p("L", "b"),
            p("L-", "b"),
            p("LL", "a"),
            p("l", "b")
        ]
    );
    // the filter is applied with a cursor too
    assert_eq!(
        page(
            &db,
            "s",
            Dir::Out,
            Some("L"),
            Some(("L", "a")),
            10,
            usize::MAX
        ),
        vec![p("L", "b")]
    );
    assert!(page(
        &db,
        "s",
        Dir::Out,
        Some("L"),
        Some(("L", "b")),
        10,
        usize::MAX
    )
    .is_empty());

    let ins = all(&db, "g", "a", Dir::In, None);
    assert_eq!(pairs(&ins), vec![p("L", "s"), p("LL", "s")]);
    assert!(ins.iter().all(|n| n.props.is_none()));
    let outs = all(&db, "g", "s", Dir::Out, Some("L"));
    assert_eq!(outs[0].props, Some(j(r#"{"w":1}"#)));
    assert_eq!(
        db.graph_edge("g", "s", "LL", "a").unwrap(),
        Some(j(r#"{"w":2}"#))
    );
    // graph_edge is directional
    assert_eq!(db.graph_edge("g", "a", "LL", "s").unwrap(), None);
    // after removal, graph_edge and neighbours agree
    assert!(db.graph_remove_edge("g", "s", "LL", "a").unwrap());
    assert_eq!(db.graph_edge("g", "s", "LL", "a").unwrap(), None);
    assert!(all(&db, "g", "s", Dir::Out, Some("LL")).is_empty());
    assert_eq!(pairs(&all(&db, "g", "a", Dir::In, None)), vec![p("L", "s")]);
}

#[test]
fn iterator_crosses_pages_while_writers_mutate() {
    let d = TestDir::new("conc");
    let db = Arc::new(Engine::open(d.s()).unwrap());
    let n = PAGE_ROWS * 3 + 17;
    db.graph_add_node("g", "hub", &e0()).unwrap();
    let id = |i: usize| format!("n{i:05}");
    for i in 0..n * 2 {
        db.graph_add_node("g", &id(i), &e0()).unwrap();
    }
    // even ids exist from the start; odd ones get added and removed during
    // the walk; every 7th even id is removed during the walk
    for i in (0..n * 2).step_by(2) {
        let label = if i.is_multiple_of(3) { "A" } else { "B" };
        db.graph_add_edge("g", "hub", label, &id(i), &e0()).unwrap();
    }
    let stable: BTreeSet<(String, String)> = (0..n * 2)
        .step_by(2)
        .filter(|i| i % 7 != 0)
        .map(|i| {
            (
                if i.is_multiple_of(3) { "A" } else { "B" }.to_string(),
                id(i),
            )
        })
        .collect();

    for round in 0..4 {
        let stop = Arc::new(AtomicBool::new(false));
        let w = {
            let db = db.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                let mut k = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    // walk both ends so writes land behind and ahead of the cursor
                    let i = if k.is_multiple_of(2) {
                        (k * 2 + 1) % (n * 2)
                    } else {
                        (n * 2 - 1 - k * 2 % (n * 2)) | 1
                    };
                    let i = i.min(n * 2 - 1);
                    let label = if i.is_multiple_of(3) { "A" } else { "B" };
                    db.graph_add_edge("g", "hub", label, &id(i), &e0()).unwrap();
                    if k.is_multiple_of(3) {
                        db.graph_remove_edge("g", "hub", label, &id(i)).unwrap();
                    }
                    let r = (k * 14) % (n * 2);
                    let rl = if r.is_multiple_of(3) { "A" } else { "B" };
                    if k.is_multiple_of(2) {
                        db.graph_remove_edge("g", "hub", rl, &id(r)).unwrap();
                    } else {
                        db.graph_add_edge("g", "hub", rl, &id(r), &e0()).unwrap();
                    }
                    if k.is_multiple_of(200) {
                        db.flush().unwrap();
                    }
                    k += 1;
                }
            })
        };
        for dir in [Dir::Out, Dir::In] {
            let (node, filter) = match dir {
                Dir::Out => ("hub", if round % 2 == 0 { None } else { Some("B") }),
                Dir::In => ("hub", None),
            };
            let mut seen: Vec<(String, String)> = Vec::new();
            for r in db.graph_neighbours("g", node, dir, filter).unwrap() {
                let nb = r.unwrap();
                let key = (nb.label.clone(), nb.id.clone());
                if let Some(prev) = seen.last() {
                    assert!(*prev < key, "order broke: {prev:?} then {key:?}");
                }
                if let Some(f) = filter {
                    assert_eq!(nb.label, f);
                }
                seen.push(key);
            }
            if dir == Dir::Out {
                let set: BTreeSet<_> = seen.iter().cloned().collect();
                for s in &stable {
                    if filter.is_none_or(|f| f == s.0) {
                        assert!(set.contains(s), "round {round}: stable edge {s:?} missed");
                    }
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        w.join().unwrap();
    }
}
