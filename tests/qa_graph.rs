#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! QA: adversarial tests for the graph layer (#97), public API only.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use youdaheDB::graph::{check_graph, check_id, check_label, GraphError, MAX_ID_LEN};
use youdaheDB::json::{self, Limits, Value};
use youdaheDB::{Engine, WriteBatch};

static SEQ: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "youdahedb-qa-graph-{}-{tag}-{n}",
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

fn sound(db: &Engine, g: &str) {
    let p = db.graph_check(g).unwrap();
    assert!(p.is_empty(), "graph {g} unsound: {p:?}");
}

#[test]
fn id_boundaries_and_odd_chars() {
    let d = TestDir::new("ids");
    let db = Engine::open(d.s()).unwrap();
    let ok_ids = [
        "a".to_string(),
        "x".repeat(MAX_ID_LEN),
        "é".repeat(MAX_ID_LEN / 2), // 512 bytes, 256 chars
        "\u{1}".to_string(),
        "a\u{1}".to_string(),
        "a\u{1}b".to_string(),
        "\u{FFFF}".to_string(),
        "\u{10FFFF}".to_string(),
        "\n\t\r\u{7f}".to_string(),
        "../..".to_string(),
        "g\u{1}x".to_string(),
        "🦀".to_string(),
    ];
    for id in &ok_ids {
        db.graph_add_node("g", id, &j(r#"{"n":1}"#)).unwrap();
        assert!(db.graph_node("g", id).unwrap().is_some(), "{id:?}");
    }
    for bad in [
        String::new(),
        "x".repeat(MAX_ID_LEN + 1),
        format!("{}a", "é".repeat(MAX_ID_LEN / 2)), // 513 bytes
        "a\0b".to_string(),
        "\0".to_string(),
    ] {
        assert!(matches!(check_id(&bad), Err(GraphError::Invalid(_))));
        assert!(matches!(
            db.graph_add_node("g", &bad, &e0()),
            Err(GraphError::Invalid(_))
        ));
        assert!(matches!(
            db.graph_node("g", &bad),
            Err(GraphError::Invalid(_))
        ));
    }
    // edges among neighbouring ids: "a", "a\u{1}", "a\u{1}b" must not bleed
    // into each other on remove_node (prefix_end bumps NUL to \u{1})
    for (s, t) in [("a", "\u{1}"), ("a\u{1}", "a"), ("a\u{1}b", "a\u{1}")] {
        db.graph_add_edge("g", s, "l", t, &e0()).unwrap();
    }
    db.graph_add_edge("g", "a", "l", "a", &e0()).unwrap(); // self loop
    assert!(db.graph_remove_node("g", "a").unwrap());
    sound(&db, "g");
    // "a\u{1}b" -> "a\u{1}" survives
    assert!(!db.graph_remove_edge("g", "a\u{1}", "l", "a").unwrap());
    assert!(db.graph_remove_edge("g", "a\u{1}b", "l", "a\u{1}").unwrap());
    sound(&db, "g");
    drop(db);
    let db = Engine::open(d.s()).unwrap();
    for id in ok_ids.iter().filter(|i| i.as_str() != "a") {
        assert!(db.graph_node("g", id).unwrap().is_some(), "{id:?}");
    }
    assert!(db.graph_node("g", "a").unwrap().is_none());
    sound(&db, "g");
}

#[test]
fn name_and_label_boundaries() {
    let n64 = "a".repeat(64);
    let n65 = "a".repeat(65);
    assert!(check_graph(&n64).is_ok());
    assert!(check_label(&n64).is_ok());
    for bad in [
        n65.as_str(),
        "",
        "g/h",
        "g.h",
        "g h",
        "é",
        "g\0",
        "g\u{1}",
        "..",
    ] {
        assert!(check_graph(bad).is_err(), "{bad:?}");
        assert!(check_label(bad).is_err(), "{bad:?}");
    }
    let d = TestDir::new("names");
    let db = Engine::open(d.s()).unwrap();
    db.graph_add_node(&n64, "x", &e0()).unwrap();
    db.graph_add_edge(&n64, "x", &n64, "x", &e0()).unwrap();
    assert!(matches!(
        db.graph_add_node(&n65, "x", &e0()),
        Err(GraphError::Invalid(_))
    ));
    assert!(matches!(
        db.graph_add_edge(&n64, "x", &n65, "x", &e0()),
        Err(GraphError::Invalid(_))
    ));
    assert!(matches!(db.graph_check(&n65), Err(GraphError::Invalid(_))));
    sound(&db, &n64);
}

#[test]
fn graphs_are_isolated() {
    let d = TestDir::new("iso");
    let db = Engine::open(d.s()).unwrap();
    for g in ["g", "g-", "g2", "g_", "G"] {
        db.graph_add_node(g, "n", &j(&format!(r#"{{"g":"{g}"}}"#)))
            .unwrap();
        db.graph_add_node(g, "m", &e0()).unwrap();
        db.graph_add_edge(g, "n", "l", "m", &e0()).unwrap();
    }
    assert!(db.graph_remove_node("g", "n").unwrap());
    assert!(db.graph_node("g", "n").unwrap().is_none());
    for g in ["g-", "g2", "g_", "G"] {
        let v = db.graph_node(g, "n").unwrap().unwrap();
        assert_eq!(v.to_json(), format!(r#"{{"g":"{g}"}}"#));
        assert!(db.graph_remove_edge(g, "n", "l", "m").unwrap(), "{g}");
        sound(&db, g);
    }
    // an edge in "g" can't use a node that only exists in "g2"
    db.graph_add_node("g2", "only2", &e0()).unwrap();
    assert!(matches!(
        db.graph_add_edge("g", "m", "l", "only2", &e0()),
        Err(GraphError::NotFound(id)) if id == "only2"
    ));
    sound(&db, "g");
    assert_eq!(db.graphs().unwrap(), vec!["G", "g", "g-", "g2", "g_"]);
}

#[test]
fn graphs_listing() {
    let d = TestDir::new("list");
    let db = Engine::open(d.s()).unwrap();
    assert!(db.graphs().unwrap().is_empty());
    // failed writes don't register a graph
    let _ = db.graph_add_node("bad", "", &e0());
    let _ = db.graph_add_node("bad", "x", &j("[1]"));
    let _ = db.graph_add_edge("bad2", "x", "l", "y", &e0());
    assert!(db.graphs().unwrap().is_empty());
    db.graph_add_node("b", "x", &e0()).unwrap();
    db.graph_add_node("a", "x", &e0()).unwrap();
    db.graph_add_node("a", "y", &e0()).unwrap();
    // removing the last node keeps the graph listed (graph keys persist)
    db.graph_remove_node("b", "x").unwrap();
    assert_eq!(db.graphs().unwrap(), vec!["a", "b"]);
    drop(db);
    let db = Engine::open(d.s()).unwrap();
    assert_eq!(db.graphs().unwrap(), vec!["a", "b"]);
}

#[test]
fn not_found_writes_nothing_and_missing_removes_are_false() {
    let d = TestDir::new("nf");
    let db = Engine::open(d.s()).unwrap();
    db.graph_add_node("g", "a", &e0()).unwrap();
    let before = db.stats().unwrap();
    assert!(matches!(
        db.graph_add_edge("g", "a", "l", "zz", &e0()),
        Err(GraphError::NotFound(id)) if id == "zz"
    ));
    assert!(matches!(
        db.graph_add_edge("g", "zz", "l", "a", &e0()),
        Err(GraphError::NotFound(id)) if id == "zz"
    ));
    assert!(matches!(
        db.graph_add_edge("nograph", "a", "l", "a", &e0()),
        Err(GraphError::NotFound(_))
    ));
    assert_eq!(format!("{:?}", db.stats().unwrap()), format!("{before:?}"));
    assert!(!db.graph_remove_node("g", "zz").unwrap());
    assert!(!db.graph_remove_node("nograph", "a").unwrap());
    assert!(!db.graph_remove_edge("g", "a", "l", "a").unwrap());
    assert!(!db.graph_remove_edge("g", "a", "l", "zz").unwrap());
    assert_eq!(db.graphs().unwrap(), vec!["g"]);
    sound(&db, "g");
    drop(db);
    let db = Engine::open(d.s()).unwrap();
    sound(&db, "g");
    assert!(db.graph_node("g", "zz").unwrap().is_none());
}

#[test]
fn props_limits() {
    let d = TestDir::new("props");
    let db = Engine::open(d.s()).unwrap();
    for bad in ["[]", "1", "\"s\"", "null", "true"] {
        assert!(matches!(
            db.graph_add_node("g", "a", &j(bad)),
            Err(GraphError::Invalid(_))
        ));
    }
    // exactly at the 4 MiB stored limit: {"k":"..."} = 8 bytes overhead
    let max = youdaheDB::graph::MAX_PROPS_LEN;
    let at = Value::Object(vec![("k".into(), Value::String("x".repeat(max - 8)))]);
    assert_eq!(at.to_json().len(), max);
    db.graph_add_node("g", "a", &at).unwrap();
    db.graph_add_edge("g", "a", "l", "a", &at).unwrap();
    let over = Value::Object(vec![("k".into(), Value::String("x".repeat(max - 7)))]);
    assert!(matches!(
        db.graph_add_node("g", "b", &over),
        Err(GraphError::Invalid(_))
    ));
    assert!(matches!(
        db.graph_add_edge("g", "a", "l2", "a", &over),
        Err(GraphError::Invalid(_))
    ));
    // too deep
    let mut deep = e0();
    for _ in 0..70 {
        deep = Value::Object(vec![("k".into(), deep)]);
    }
    assert!(matches!(
        db.graph_add_node("g", "c", &deep),
        Err(GraphError::Invalid(_))
    ));
    assert!(db.graph_node("g", "b").unwrap().is_none());
    assert!(db.graph_node("g", "c").unwrap().is_none());
    drop(db);
    let db = Engine::open(d.s()).unwrap();
    assert_eq!(
        db.graph_node("g", "a").unwrap().unwrap().to_json().len(),
        max
    );
    assert!(db.graph_remove_node("g", "a").unwrap());
    sound(&db, "g");
}

#[test]
fn public_kv_cannot_touch_graph_keys() {
    let d = TestDir::new("kv");
    let db = Engine::open(d.s()).unwrap();
    db.graph_add_node("g", "a", &e0()).unwrap();
    db.graph_add_edge("g", "a", "l", "a", &e0()).unwrap();
    db.put("user", "v").unwrap();
    for k in [
        "\0gn\0g\0a",
        "\0g\0g",
        "\0ge\0g\0a\0l\0a",
        "\0gr\0g\0a\0l\0a",
        "\0",
    ] {
        assert!(db.get(k).is_err(), "get {k:?}");
        assert!(db.put(k, "x").is_err(), "put {k:?}");
        assert!(db.delete(k).is_err(), "delete {k:?}");
        let mut b = WriteBatch::new();
        b.put("ok", "1").delete(k);
        assert!(db.write(b).is_err(), "batch {k:?}");
        assert!(db.get("ok").unwrap().is_none(), "batch partially applied");
    }
    let keys = |s: youdaheDB::Scan<'_>| -> Vec<String> {
        s.iter().unwrap().map(|r| r.unwrap().0).collect()
    };
    assert_eq!(keys(db.scan().unwrap()), vec!["user"]);
    assert!(keys(db.scan_prefix("\0").unwrap()).is_empty());
    assert!(keys(db.scan_prefix("\0g").unwrap()).is_empty());
    assert!(keys(db.scan_range(Some("\0"), Some("\u{1}")).unwrap()).is_empty());
    assert!(keys(db.scan_range(Some("\0g"), None).unwrap()) == vec!["user"]);
    assert!(keys(db.scan_range(None, Some("\u{2}")).unwrap()).is_empty());
    // graph survived
    assert!(db.graph_node("g", "a").unwrap().is_some());
    sound(&db, "g");
}

#[test]
fn concurrent_storm_then_reopen() {
    let d = TestDir::new("storm");
    let ids = ["a", "b", "c", "d", "e", "f"];
    let labels = ["x", "y"];
    for round in 0..2 {
        let db = Engine::open(d.s()).unwrap();
        for id in ids {
            db.graph_add_node("g", id, &e0()).unwrap();
        }
        let handles: Vec<_> = (0..8u64)
            .map(|t| {
                let db = db.clone();
                thread::spawn(move || {
                    let mut r = 0x9E37_79B9_7F4A_7C15u64 ^ (t + 1) ^ (round << 8);
                    let mut next = || {
                        r ^= r << 13;
                        r ^= r >> 7;
                        r ^= r << 17;
                        r
                    };
                    for _ in 0..60 {
                        let s = ids[(next() % 6) as usize];
                        let t2 = ids[(next() % 6) as usize];
                        let l = labels[(next() % 2) as usize];
                        match next() % 4 {
                            0 => match db.graph_add_edge("g", s, l, t2, &e0()) {
                                Ok(()) | Err(GraphError::NotFound(_)) => {}
                                Err(e) => panic!("{e}"),
                            },
                            1 => {
                                db.graph_remove_edge("g", s, l, t2).unwrap();
                            }
                            2 => {
                                db.graph_remove_node("g", s).unwrap();
                            }
                            _ => db.graph_add_node("g", s, &e0()).unwrap(),
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        sound(&db, "g");
        db.flush().unwrap();
        sound(&db, "g");
        drop(db);
        let db = Engine::open(d.s()).unwrap();
        sound(&db, "g");
    }
}
