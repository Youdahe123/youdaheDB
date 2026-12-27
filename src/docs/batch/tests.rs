#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use super::super::index::tests::{assert_exact, db, j, settle};
use super::super::index::MAX_ENTRIES_PER_DOC;
use super::super::IndexState;
use super::*;
use crate::env::dying::{Dying, DyingEnv};
use crate::env::{EnvRef, MemEnv};
use std::sync::Arc;

fn put(key: &str, value: &str) -> Op {
    Op::Put {
        key: key.into(),
        value: value.into(),
    }
}
fn delete(key: &str) -> Op {
    Op::Delete { key: key.into() }
}
fn upsert(coll: &str, id: &str, doc: &str) -> Op {
    Op::Upsert {
        coll: coll.into(),
        id: id.into(),
        doc: doc.into(),
    }
}
fn delete_doc(coll: &str, id: &str) -> Op {
    Op::DeleteDoc {
        coll: coll.into(),
        id: id.into(),
    }
}

// every live key: the user's, the documents, their registry and indexes
fn everything(e: &Engine) -> Vec<(String, String)> {
    let scan = e.scan_range_system(None, None).unwrap();
    let rows = scan.iter().unwrap().map(|r| r.unwrap()).collect();
    rows
}

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn random_op(r: &mut Rng) -> Op {
    let coll = ["a", "b", "plain"][r.next(3) as usize];
    let id = r.next(12).to_string();
    match r.next(6) {
        0 => put(&format!("k{}", r.next(8)), &r.next(100).to_string()),
        1 => delete(&format!("k{}", r.next(8))),
        2 => delete_doc(coll, &id),
        _ => {
            let n = r.next(5);
            upsert(
                coll,
                &id,
                &format!(r#"{{"n": [{n}, {}], "s":"x{n}"}}"#, n + 1),
            )
        }
    }
}

#[test]
fn a_batch_equals_its_operations_one_by_one() {
    for seed in 1..=40u64 {
        let (_a, batched) = db(seed);
        let (_b, single) = db(seed);
        for e in [&batched, &single] {
            for (coll, path) in [("a", "n"), ("a", "s"), ("b", "n")] {
                e.create_index(coll, path).unwrap();
                settle(e, coll);
            }
        }
        let mut r = Rng(seed * 7919);
        for _ in 0..15 {
            let ops: Vec<Op> = (0..r.next(40)).map(|_| random_op(&mut r)).collect();
            batched.write_ops(&ops).unwrap();
            for op in &ops {
                match op {
                    Op::Put { key, value } => single.put(key, value).unwrap(),
                    Op::Delete { key } => single.delete(key).unwrap(),
                    Op::Upsert { coll, id, doc } => single.doc_upsert(coll, id, &j(doc)).unwrap(),
                    Op::DeleteDoc { coll, id } => {
                        single.doc_delete(coll, id).unwrap();
                    }
                }
            }
            assert_eq!(everything(&batched), everything(&single), "seed {seed}");
        }
        assert_exact(&batched, "a");
        assert_exact(&batched, "b");
    }
}

#[test]
fn one_bad_operation_refuses_them_all_and_is_named() {
    let (_m, e) = db(1);
    e.create_index("c", "t").unwrap();
    settle(&e, "c");
    let before = everything(&e);
    let many: Vec<String> = (0..=MAX_ENTRIES_PER_DOC).map(|i| i.to_string()).collect();
    let wide = format!(r#"{{"t":[{}]}}"#, many.join(","));
    for (bad, named) in [
        (upsert("c", "x", "{"), "batch op 3 (c/x): "),
        (upsert("c", "x", "[1]"), "batch op 3 (c/x): "),
        (upsert("no spaces", "x", "{}"), "batch op 3 (no spaces/x): "),
        (upsert("c", "", "{}"), "batch op 3 (c/): "),
        (delete_doc("c", "a\0b"), "batch op 3 (c/a\\0b): "),
        (put("\0d\0c\0x", "{}"), "batch op 3: "),
        (delete("\0c\0c"), "batch op 3: "),
        (put(&"k".repeat(70_000), ""), "batch op 3: "),
        // found only once the index entries are worked out
        (upsert("c", "x", &wide), "batch op 3 (c/x): "),
    ] {
        let ops = [
            put("k", "v"),
            upsert("c", "1", r#"{"t":1}"#),
            upsert("new", "1", "{}"),
            bad,
        ];
        let err = e.write_ops(&ops).unwrap_err();
        assert_eq!(err.op, Some(3), "{err}");
        assert!(err.to_string().starts_with(named), "{err}");
        assert_eq!(everything(&e), before, "{err}");
    }
    // a document over the cap that a later operation replaces is never stored
    e.write_ops(&[upsert("c", "x", &wide), upsert("c", "x", r#"{"t":1}"#)])
        .unwrap();
    assert_exact(&e, "c");
}

#[test]
fn an_empty_batch_and_repeated_or_missing_targets_are_fine() {
    let (_m, e) = db(2);
    e.write_ops(&[]).unwrap();
    assert!(everything(&e).is_empty());
    e.write_ops(&[
        delete("nope"),
        delete_doc("c", "nope"),
        put("k", "1"),
        put("k", "2"),
        upsert("c", "1", r#"{"v":1}"#),
        upsert("c", "1", r#"{ "v" : 2 }"#),
        upsert("gone", "1", "{}"),
        delete_doc("gone", "1"),
    ])
    .unwrap();
    assert_eq!(e.get("k").unwrap().as_deref(), Some("2"));
    assert_eq!(e.doc_get("c", "1").unwrap(), Some(j(r#"{"v":2}"#)));
    assert_eq!(e.doc_get("gone", "1").unwrap(), None);
    assert_eq!(e.collections().unwrap(), ["c", "gone"]);
}

#[test]
fn the_limits_hold_at_their_edges() {
    let (_m, e) = db(3);
    let ops = vec![delete("k"); MAX_BATCH_OPS];
    e.write_ops(&ops).unwrap();
    let ops = vec![delete("k"); MAX_BATCH_OPS + 1];
    let err = e.write_ops(&ops).unwrap_err();
    assert!(matches!(err.error, DocError::BatchTooLarge(_)), "{err}");

    // 16 MiB in the log, to the byte: 4 entries of 8 + 1 + value
    let value = |n: usize| "v".repeat(n);
    let full = MAX_BATCH_BODY / 4 - 9;
    let mut ops: Vec<Op> = ["a", "b", "c", "d"]
        .iter()
        .map(|k| put(k, &value(full)))
        .collect();
    e.write_ops(&ops).unwrap();
    ops[3] = put("d", &value(full + 1));
    let err = e.write_ops(&ops).unwrap_err();
    assert_eq!(err.op, Some(3));
    assert!(matches!(err.error, DocError::BatchTooLarge(_)), "{err}");
}

// Index entries can make a small request huge. Building stops when the
// batch passes the limit, not after working out every document's entries.
#[test]
fn a_batch_blown_up_by_its_index_entries_stops_early() {
    let (_m, e) = db(4);
    e.create_index("c", "t").unwrap();
    settle(&e, "c");
    let items: Vec<String> = (0..MAX_ENTRIES_PER_DOC).map(|i| i.to_string()).collect();
    let doc = format!(r#"{{"t":[{}]}}"#, items.join(","));
    let ops: Vec<Op> = (0..1000)
        .map(|i| upsert("c", &format!("{i:0>500}"), &doc))
        .collect();
    let err = e.write_ops(&ops).unwrap_err();
    assert!(matches!(err.error, DocError::BatchTooLarge(_)), "{err}");
    let stopped = err.op.unwrap();
    assert!((1..50).contains(&stopped), "stopped at {stopped}");
    assert!(e.doc_scan("c", None, 1).unwrap().is_empty());
    // what fits still goes in
    e.write_ops(&ops[..stopped]).unwrap();
    assert_exact(&e, "c");
}

#[test]
fn a_building_index_that_cannot_take_a_document_fails_with_the_batch() {
    let many: Vec<String> = (0..=MAX_ENTRIES_PER_DOC).map(|i| i.to_string()).collect();
    let wide = format!(r#"{{"t":[{}],"u":1}}"#, many.join(","));
    let mut hit = 0;
    for seed in 0..5 {
        let (_m, e) = db(50 + seed);
        for coll in ["a", "b"] {
            let fill: Vec<Op> = (0..5000)
                .map(|i| upsert(coll, &format!("{i:05}"), r#"{"t":1,"u":1}"#))
                .collect();
            e.write_ops(&fill).unwrap();
        }
        for coll in ["a", "b"] {
            e.create_index(coll, "t").unwrap();
        }
        // both collections, and two documents in one of them
        let r = e.write_ops(&[
            upsert("a", "x", &wide),
            upsert("a", "y", &wide),
            upsert("b", "x", &wide),
        ]);
        settle(&e, "a");
        settle(&e, "b");
        match r {
            Ok(()) => {
                hit += 1;
                for coll in ["a", "b"] {
                    let d = &e.indexes(coll).unwrap()[0];
                    assert!(matches!(d.state, IndexState::Failed(_)), "{d:?}");
                }
                assert!(e.doc_get("a", "y").unwrap().is_some());
            }
            // one went ready first: refused whole
            Err(err) => {
                assert!(matches!(err.error, DocError::Invalid(_)), "{err}");
                assert!(e.doc_get("a", "x").unwrap().is_none());
                assert!(e.doc_get("b", "x").unwrap().is_none());
            }
        }
        assert_exact(&e, "a");
        assert_exact(&e, "b");
    }
    assert!(
        hit > 0,
        "the batch never landed while the indexes were building"
    );
}

#[test]
fn batches_racing_each_other_and_index_changes_stay_exact() {
    for seed in 0..4u64 {
        let (_m, e) = db(200 + seed);
        std::thread::scope(|s| {
            for t in 0..4u64 {
                let e = e.clone();
                s.spawn(move || {
                    let mut r = Rng((seed + 1) * 1000 + t);
                    for _ in 0..60 {
                        let ops: Vec<Op> = (0..30).map(|_| random_op(&mut r)).collect();
                        e.write_ops(&ops).unwrap();
                        let _ = e.doc_upsert("a", &r.next(12).to_string(), &j(r#"{"n":9}"#));
                    }
                });
            }
            let e = e.clone();
            s.spawn(move || {
                for _ in 0..10 {
                    e.create_index("a", "n").unwrap();
                    e.create_index("b", "s").unwrap();
                    e.drop_index("a", "n").unwrap();
                    e.drop_index("b", "s").unwrap();
                }
                e.create_index("a", "n").unwrap();
                e.create_index("b", "s").unwrap();
            });
        });
        settle(&e, "a");
        settle(&e, "b");
        assert_exact(&e, "a");
        assert_exact(&e, "b");
    }
}

// Batches past LARGE take turns: with every stripe pattern racing, none
// waits forever.
#[test]
fn large_batches_take_turns_without_deadlock() {
    let (_m, e) = db(5);
    e.create_index("c", "t").unwrap();
    settle(&e, "c");
    let items: Vec<String> = (0..MAX_ENTRIES_PER_DOC).map(|i| i.to_string()).collect();
    let doc = format!(r#"{{"t":[{}]}}"#, items.join(","));
    std::thread::scope(|s| {
        for t in 0..6 {
            let (e, doc) = (e.clone(), doc.clone());
            s.spawn(move || {
                // about 8 MiB each with their entries; ids overlap
                let ops: Vec<Op> = (t..t + 7)
                    .map(|i| upsert("c", &format!("{i:0>500}"), &doc))
                    .collect();
                e.write_ops(&ops).unwrap();
            });
        }
    });
    assert_eq!(e.doc_scan("c", None, 100).unwrap().len(), 12);
    assert_exact(&e, "c");
}

#[test]
fn a_crash_at_every_write_leaves_whole_batches_only() {
    // batch n sets every one of these to n, so any mix shows
    let batch = |n: usize| {
        let doc = format!(r#"{{"n":{n}}}"#);
        let mut ops = vec![put("k1", &n.to_string()), put("k2", &n.to_string())];
        ops.extend((0..5).map(|i| upsert("c", &i.to_string(), &doc)));
        ops.push(upsert("d", "x", &doc));
        // present after even batches only
        ops.push(if n.is_multiple_of(2) {
            upsert("c", "even", &doc)
        } else {
            delete_doc("c", "even")
        });
        ops
    };
    let mut finished = false;
    for budget in 0..2_000u64 {
        let m = Arc::new(MemEnv::new(21));
        let dying = Dying::new(&m, budget);
        let env: EnvRef = Arc::new(DyingEnv(dying.clone()));
        let mut acked = 0;
        if let Ok(e) = Engine::open_with_env(&env, "db") {
            if e.create_index("c", "n").is_ok() {
                for n in 1..=8 {
                    if e.write_ops(&batch(n)).is_err() {
                        break;
                    }
                    acked = n;
                }
            }
        }
        let menv: EnvRef = m.clone();
        let e = Engine::open_with_env(&menv, "db").unwrap();
        settle(&e, "c");
        assert_exact(&e, "c");
        let n: usize = e.get("k1").unwrap().map_or(0, |v| v.parse().unwrap());
        assert!(
            n == acked || n == acked + 1,
            "budget {budget}: {n}, {acked}"
        );
        if n > 0 {
            let doc = Some(j(&format!(r#"{{"n":{n}}}"#)));
            assert_eq!(e.get("k2").unwrap(), Some(n.to_string()));
            for i in 0..5 {
                assert_eq!(e.doc_get("c", &i.to_string()).unwrap(), doc);
            }
            assert_eq!(e.doc_get("d", "x").unwrap(), doc);
            assert_eq!(
                e.doc_get("c", "even").unwrap().is_some(),
                n.is_multiple_of(2)
            );
            assert_eq!(e.collections().unwrap(), ["c", "d"]);
        }
        if acked == 8 {
            assert!(budget > 24, "only {budget} crash points");
            finished = true;
            break;
        }
    }
    assert!(finished, "the workload never ran to completion");
}
