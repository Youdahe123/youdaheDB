#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use super::*;
use crate::env::dying::{Dying, DyingEnv};
use crate::env::MemEnv;
use std::time::{Duration, Instant};

pub(in crate::docs) fn db(seed: u64) -> (Arc<MemEnv>, Engine) {
    let m = Arc::new(MemEnv::new(seed));
    let env: EnvRef = m.clone();
    let e = Engine::open_with_env(&env, "db").unwrap();
    (m, e)
}

pub(in crate::docs) fn j(s: &str) -> Value {
    json::parse(s, Limits::default()).unwrap()
}

// waits until no index of `coll` is building or dropping
pub(in crate::docs) fn settle(e: &Engine, coll: &str) {
    let t = Instant::now();
    loop {
        let busy = e
            .indexes(coll)
            .unwrap()
            .iter()
            .any(|d| matches!(d.state, IndexState::Building | IndexState::Dropping));
        if !busy {
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(60), "jobs never settled");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn ids(page: &FindPage) -> Vec<&str> {
    page.rows.iter().map(|(id, _)| id.as_str()).collect()
}

fn find_all(e: &Engine, coll: &str, path: &str, cond: &Cond, page: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut after = None;
    loop {
        let p = e
            .find(coll, path, cond, after.as_deref(), page, usize::MAX)
            .unwrap();
        out.extend(p.rows.into_iter().map(|(id, _)| id));
        match p.next {
            Some(n) => after = Some(n),
            None => return out,
        }
    }
}

// the index on disk must be exactly what the documents imply
pub(in crate::docs) fn assert_exact(e: &Engine, coll: &str) {
    for def in e.indexes(coll).unwrap() {
        let prefix = entry_prefix(coll, def.gen);
        let scan = e
            .scan_range_system(Some(&prefix), Some(&prefix_end(&prefix)))
            .unwrap();
        let stored: BTreeSet<String> = scan.iter().unwrap().map(|r| r.unwrap().0).collect();
        drop(scan);
        match def.state {
            IndexState::Ready => {
                let mut want = BTreeSet::new();
                for (id, doc) in e.doc_scan(coll, None, usize::MAX).unwrap() {
                    want.extend(entries(coll, &id, &def, &doc));
                }
                assert_eq!(stored, want, "index {} of {coll}", def.path);
            }
            IndexState::Failed(_) => {}
            ref s => panic!("unsettled index: {s:?}"),
        }
    }
}

fn eq(s: &str) -> Cond {
    Cond::Eq(j(s))
}

fn range(lo: Option<(&str, bool)>, hi: Option<(&str, bool)>) -> Cond {
    Cond::Range {
        lower: lo.map(|(v, i)| (j(v), i)),
        upper: hi.map(|(v, i)| (j(v), i)),
    }
}

#[test]
fn finds_by_equality_and_range() {
    let (_m, e) = db(1);
    e.create_index("users", "age").unwrap();
    e.create_index("users", "address.city").unwrap();
    for (id, doc) in [
        ("ada", r#"{"age":36,"address":{"city":"London"}}"#),
        ("bob", r#"{"age":36.0,"address":{"city":"Paris"}}"#),
        ("cy", r#"{"age":12,"address":{"city":"London"}}"#),
        ("di", r#"{"age":"36"}"#),
        ("ed", r#"{"name":"no age"}"#),
        ("fay", r#"{"age":-5}"#),
        ("gus", r#"{"age":null}"#),
    ] {
        e.doc_insert("users", id, &j(doc)).unwrap();
    }
    settle(&e, "users");
    let f = |c: &Cond| find_all(&e, "users", "age", c, 100);
    assert_eq!(f(&eq("36")), ["ada", "bob"], "1 == 1.0, and not the string");
    assert_eq!(f(&eq("\"36\"")), ["di"]);
    assert_eq!(f(&eq("null")), ["gus"], "a missing field isn't null");
    assert_eq!(f(&range(Some(("0", false)), None)), ["cy", "ada", "bob"]);
    assert_eq!(f(&range(None, Some(("36", false)))), ["fay", "cy"]);
    assert_eq!(
        f(&range(Some(("12", true)), Some(("36", true)))),
        ["cy", "ada", "bob"]
    );
    assert_eq!(
        f(&range(Some(("\"\"", true)), None)),
        ["di"],
        "strings only"
    );
    assert_eq!(
        find_all(&e, "users", "address.city", &eq("\"London\""), 1),
        ["ada", "cy"]
    );
    // bounds of two types, no bound, a container value
    for bad in [
        range(Some(("1", true)), Some(("\"a\"", true))),
        range(None, None),
        eq("[1]"),
    ] {
        assert!(matches!(
            e.find("users", "age", &bad, None, 10, usize::MAX),
            Err(DocError::Invalid(_))
        ));
    }
    assert!(matches!(
        e.find("users", "name", &eq("1"), None, 10, usize::MAX),
        Err(DocError::NotFound)
    ));
    assert_exact(&e, "users");
}

#[test]
fn writes_keep_the_index_current() {
    let (_m, e) = db(2);
    e.create_index("c", "n").unwrap();
    e.doc_insert("c", "1", &j(r#"{"n":1}"#)).unwrap();
    e.doc_upsert("c", "2", &j(r#"{"n":2}"#)).unwrap();
    e.doc_replace("c", "1", &j(r#"{"n":3}"#)).unwrap();
    e.doc_patch("c", "2", &j(r#"{"n":null}"#)).unwrap();
    e.doc_upsert("c", "4", &j(r#"{"n":3}"#)).unwrap();
    e.doc_delete("c", "4").unwrap();
    settle(&e, "c");
    assert_eq!(find_all(&e, "c", "n", &eq("3"), 10), ["1"]);
    assert!(find_all(&e, "c", "n", &eq("1"), 10).is_empty());
    assert!(find_all(&e, "c", "n", &eq("2"), 10).is_empty());
    assert_exact(&e, "c");
}

#[test]
fn arrays_match_per_element_and_once_per_find() {
    let (_m, e) = db(3);
    e.create_index("c", "tags").unwrap();
    e.doc_insert("c", "x", &j(r#"{"tags":[1,2,3,[9],{"a":1},2]}"#))
        .unwrap();
    e.doc_insert("c", "y", &j(r#"{"tags":2}"#)).unwrap();
    e.doc_insert("c", "z", &j(r#"{"tags":{"a":2}}"#)).unwrap();
    settle(&e, "c");
    assert_eq!(find_all(&e, "c", "tags", &eq("2"), 10), ["x", "y"]);
    assert!(find_all(&e, "c", "tags", &eq("9"), 10).is_empty(), "nested");
    // three matching elements of x, one page at a time: x once
    for page in [1, 2, 100] {
        assert_eq!(
            find_all(
                &e,
                "c",
                "tags",
                &range(Some(("0", true)), Some(("10", true))),
                page
            ),
            ["x", "y"],
            "page {page}"
        );
    }
}

#[test]
fn ids_at_the_top_of_unicode_are_found() {
    let (_m, e) = db(4);
    e.create_index("c", "v").unwrap();
    for id in ["\u{10ffff}", "\u{10ffff}\u{10ffff}", "a"] {
        e.doc_insert("c", id, &j(r#"{"v":"k"}"#)).unwrap();
    }
    e.doc_insert("c", "b", &j(r#"{"v":"k\u0000"}"#)).unwrap();
    settle(&e, "c");
    assert_eq!(
        find_all(&e, "c", "v", &eq("\"k\""), 1),
        ["a", "\u{10ffff}", "\u{10ffff}\u{10ffff}"]
    );
}

#[test]
fn long_values_are_found_through_their_cut_encoding() {
    let (_m, e) = db(5);
    e.create_index("c", "s").unwrap();
    let base = "x".repeat(enc::MAX_CHARS);
    for (id, s) in [
        ("1", format!("{base}a")),
        ("2", format!("{base}b")),
        ("3", base.clone()),
    ] {
        e.doc_insert(
            "c",
            id,
            &Value::Object(vec![("s".into(), Value::String(s))]),
        )
        .unwrap();
    }
    settle(&e, "c");
    let s = |v: String| Value::String(v);
    let f = |c: Cond| find_all(&e, "c", "s", &c, 10);
    assert_eq!(f(Cond::Eq(s(format!("{base}b")))), ["2"]);
    assert_eq!(f(Cond::Eq(s(base.clone()))), ["3"]);
    assert_eq!(
        f(Cond::Range {
            lower: Some((s(format!("{base}a")), false)),
            upper: None
        }),
        ["2"]
    );
}

#[test]
fn backfill_indexes_existing_documents_and_finds_wait_for_it() {
    let (_m, e) = db(6);
    for i in 0..500 {
        e.doc_insert(
            "c",
            &format!("{i:04}"),
            &j(&format!(r#"{{"n":{}}}"#, i % 10)),
        )
        .unwrap();
    }
    e.create_index("c", "n").unwrap();
    match e.find("c", "n", &eq("3"), None, 10, usize::MAX) {
        Ok(_) | Err(DocError::Building(_)) => {}
        Err(other) => panic!("{other:?}"),
    }
    settle(&e, "c");
    assert_eq!(find_all(&e, "c", "n", &eq("3"), 7).len(), 50);
    assert_eq!(e.indexes("c").unwrap()[0].state, IndexState::Ready);
    assert_exact(&e, "c");
}

#[test]
fn writers_racing_a_backfill_leave_it_exact() {
    for seed in 0..6 {
        let (_m, e) = db(100 + seed);
        for i in 0..300 {
            e.doc_insert(
                "c",
                &format!("{i:03}"),
                &j(&format!(r#"{{"n":{}}}"#, i % 7)),
            )
            .unwrap();
        }
        std::thread::scope(|s| {
            for t in 0..4u64 {
                let e = e.clone();
                s.spawn(move || {
                    let mut r = seed * 31 + t + 1;
                    for _ in 0..300 {
                        r ^= r << 13;
                        r ^= r >> 7;
                        r ^= r << 17;
                        let id = format!("{:03}", r % 330);
                        let n = r % 7;
                        let _ = match r % 4 {
                            0 => e.doc_delete("c", &id).map(|_| ()),
                            1 => e.doc_upsert("c", &id, &j(&format!(r#"{{"n":{n}}}"#))),
                            2 => e
                                .doc_patch("c", &id, &j(&format!(r#"{{"n":[{n},{}]}}"#, n + 1)))
                                .map(|_| ()),
                            _ => e.doc_insert("c", &id, &j(&format!(r#"{{"n":{n}}}"#))),
                        };
                    }
                });
            }
            let e2 = e.clone();
            s.spawn(move || {
                e2.create_index("c", "n").unwrap();
            });
        });
        settle(&e, "c");
        assert_eq!(
            e.indexes("c").unwrap()[0].state,
            IndexState::Ready,
            "seed {seed}"
        );
        assert_exact(&e, "c");
    }
}

#[test]
fn drop_deletes_entries_and_a_recreate_starts_clean() {
    let (_m, e) = db(7);
    for i in 0..100 {
        e.doc_insert("c", &format!("{i}"), &j(r#"{"a":1}"#))
            .unwrap();
    }
    e.create_index("c", "a").unwrap();
    settle(&e, "c");
    let old = e.indexes("c").unwrap()[0].gen;
    e.drop_index("c", "a").unwrap();
    assert!(matches!(e.drop_index("c", "a"), Err(DocError::NotFound)));
    e.create_index("c", "a").unwrap();
    assert!(matches!(e.create_index("c", "a"), Err(DocError::Conflict)));
    settle(&e, "c");
    let defs = e.indexes("c").unwrap();
    assert_eq!(defs.len(), 1);
    assert!(defs[0].gen > old);
    let prefix = entry_prefix("c", old);
    let left = e
        .scan_range_system(Some(&prefix), Some(&prefix_end(&prefix)))
        .unwrap()
        .iter()
        .unwrap()
        .count();
    assert_eq!(left, 0);
    assert_eq!(find_all(&e, "c", "a", &eq("1"), 1000).len(), 100);
    assert_exact(&e, "c");
}

#[test]
fn generation_high_water_survives_drop_cleanup_and_reopen() {
    let m = Arc::new(MemEnv::new(70));
    let env: EnvRef = m.clone();
    let old;
    {
        let e = Engine::open_with_env(&env, "db").unwrap();
        e.create_index("c", "a").unwrap();
        settle(&e, "c");
        old = e.indexes("c").unwrap()[0].gen;
        e.drop_index("c", "a").unwrap();
        settle(&e, "c");
        assert!(e.indexes("c").unwrap().is_empty());
    }

    let e = Engine::open_with_env(&env, "db").unwrap();
    e.create_index("c", "a").unwrap();
    settle(&e, "c");
    let new = e.indexes("c").unwrap()[0].gen;
    assert!(new > old);
}

#[test]
fn legacy_definitions_seed_the_generation_high_water_mark() {
    let m = Arc::new(MemEnv::new(72));
    let env: EnvRef = m.clone();
    let old;
    {
        let e = Engine::open_with_env(&env, "db").unwrap();
        e.create_index("c", "a").unwrap();
        settle(&e, "c");
        old = e.indexes("c").unwrap()[0].gen;
        let mut batch = WriteBatch::new();
        batch.delete(&generation_key("c"));
        e.write_system(batch).unwrap();
    }

    let e = Engine::open_with_env(&env, "db").unwrap();
    e.create_index("c", "b").unwrap();
    settle(&e, "c");
    let new = e
        .indexes("c")
        .unwrap()
        .into_iter()
        .find(|def| def.path == "b")
        .unwrap()
        .gen;
    assert!(new > old);
}

#[test]
fn exhausted_generation_space_does_not_wrap() {
    let (_m, e) = db(71);
    e.doc_locks()
        .indexes
        .generations
        .lock()
        .unwrap()
        .insert("c".to_string(), u64::MAX);

    assert!(matches!(
        e.create_index("c", "a"),
        Err(DocError::Invalid(reason)) if reason.contains("generation space exhausted")
    ));
    assert!(e.indexes("c").unwrap().is_empty());
}

#[test]
fn too_many_entries_refuse_on_ready_and_fail_on_building() {
    let (_m, e) = db(8);
    let wide = |n: usize| {
        let items: Vec<String> = (0..n).map(|i| i.to_string()).collect();
        j(&format!(r#"{{"t":[{}],"u":1}}"#, items.join(",")))
    };
    e.create_index("c", "t").unwrap();
    settle(&e, "c");
    assert!(matches!(
        e.doc_insert("c", "big", &wide(MAX_ENTRIES_PER_DOC + 1)),
        Err(DocError::Invalid(_))
    ));
    e.doc_insert("c", "ok", &wide(MAX_ENTRIES_PER_DOC)).unwrap();
    // a second index on a collection where a document is over the cap
    // with it: the build fails, and the document stays writable
    e.create_index("c", "u").unwrap();
    settle(&e, "c");
    let u = e
        .indexes("c")
        .unwrap()
        .into_iter()
        .find(|d| d.path == "u")
        .unwrap();
    assert!(matches!(u.state, IndexState::Failed(_)), "{u:?}");
    e.doc_patch("c", "ok", &j(r#"{"u":2}"#)).unwrap();
    assert!(matches!(
        e.find("c", "u", &eq("2"), None, 10, usize::MAX),
        Err(DocError::Invalid(_))
    ));
    assert_exact(&e, "c");
}

#[test]
fn closing_mid_backfill_and_reopening_finishes_it() {
    let m = Arc::new(MemEnv::new(9));
    let env: EnvRef = m.clone();
    {
        let e = Engine::open_with_env(&env, "db").unwrap();
        for i in 0..2000 {
            e.doc_insert(
                "c",
                &format!("{i:05}"),
                &j(&format!(r#"{{"n":{}}}"#, i % 13)),
            )
            .unwrap();
        }
        e.create_index("c", "n").unwrap();
        // dropped at once: must return, with the jobs thread joined
    }
    let e = Engine::open_with_env(&env, "db").unwrap();
    settle(&e, "c");
    assert_exact(&e, "c");
    assert_eq!(find_all(&e, "c", "n", &eq("0"), 50).len(), 154);
}

#[test]
fn find_pages_stop_at_the_byte_budget() {
    let (_m, e) = db(10);
    e.create_index("c", "k").unwrap();
    let big = "z".repeat(1000);
    for i in 0..10 {
        e.doc_insert(
            "c",
            &format!("{i}"),
            &j(&format!(r#"{{"k":1,"b":"{big}"}}"#)),
        )
        .unwrap();
    }
    settle(&e, "c");
    let p = e.find("c", "k", &eq("1"), None, 100, 2500).unwrap();
    // ~1 KB rows: a third would pass 2,500 bytes
    assert_eq!(ids(&p), ["0", "1"]);
    assert!(p.next.is_some());
    let p = e.find("c", "k", &eq("1"), None, 100, 1).unwrap();
    assert_eq!(p.rows.len(), 1, "always one row");
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Insert(&'static str, &'static str),
    Patch(&'static str, &'static str),
    Delete(&'static str),
    Create(&'static str),
    Drop(&'static str),
}

fn run(e: &Engine, op: Op) -> DocResult<()> {
    match op {
        Op::Insert(id, d) => e.doc_insert("c", id, &j(d)),
        Op::Patch(id, d) => e.doc_patch("c", id, &j(d)).map(|_| ()),
        Op::Delete(id) => e.doc_delete("c", id).map(|_| ()),
        Op::Create(p) => e.create_index("c", p),
        Op::Drop(p) => e.drop_index("c", p),
    }
}

#[test]
fn qa_a_crash_at_every_write_leaves_documents_and_indexes_agreeing() {
    let ops = [
        Op::Insert("1", r#"{"a":1,"t":["x","y"]}"#),
        Op::Insert("2", r#"{"a":2,"t":"x"}"#),
        Op::Create("a"),
        Op::Insert("3", r#"{"a":1}"#),
        Op::Patch("1", r#"{"a":5}"#),
        Op::Create("t"),
        Op::Delete("2"),
        Op::Patch("3", r#"{"t":["z","x"]}"#),
        Op::Drop("a"),
        Op::Insert("4", r#"{"a":1,"t":"y"}"#),
        Op::Create("a"),
        Op::Patch("4", r#"{"a":null}"#),
    ];
    let mut finished = false;
    for budget in 0..2_000u64 {
        let m = Arc::new(MemEnv::new(11));
        let dying = Dying::new(&m, budget);
        let env: EnvRef = Arc::new(DyingEnv(dying.clone()));
        let mut done = 0;
        if let Ok(e) = Engine::open_with_env(&env, "db") {
            for op in ops {
                if run(&e, op).is_err() {
                    break;
                }
                done += 1;
            }
        }
        finished = done == ops.len();
        let menv: EnvRef = m.clone();
        let e = Engine::open_with_env(&menv, "db").unwrap();
        settle(&e, "c");
        assert_exact(&e, "c");
        // acked index operations stuck
        let paths: Vec<String> = e
            .indexes("c")
            .unwrap()
            .into_iter()
            .map(|d| d.path)
            .collect();
        if (6..9).contains(&done) {
            assert!(
                paths.contains(&"a".to_string()) && paths.contains(&"t".to_string()),
                "budget {budget}: {paths:?}"
            );
        }
        if done >= 11 {
            assert_eq!(paths.len(), 2, "budget {budget}: {paths:?}");
        }
        if finished {
            // the crash points covered every operation, not a lucky few
            eprintln!("crash points tried: {budget}");
            assert!(budget > ops.len() as u64 * 3, "only {budget} crash points");
            break;
        }
    }
    assert!(
        finished,
        "the workload never ran to completion: raise the budget"
    );
}

#[test]
fn split_entry_inverts_the_key_layout() {
    for v in [
        "null",
        "false",
        "true",
        "0",
        "-1.5",
        "1e9",
        "\"\"",
        "\"a\\u0000\\u0001b\"",
    ] {
        let (e, _) = enc(&j(v)).unwrap();
        for id in ["x", "\u{10ffff}", "a b"] {
            let s = format!("{e}{id}");
            assert_eq!(split_entry(&s), Some((e.as_str(), id)), "{v} {id:?}");
        }
    }
    let cut = Value::String("q".repeat(enc::MAX_CHARS + 5));
    let (e, _) = enc(&cut).unwrap();
    assert_eq!(split_entry(&format!("{e}id")), Some((e.as_str(), "id")));
    for bad in ["", "z", "d9", "d1abc", "e\u{1}\u{9}"] {
        assert_eq!(split_entry(bad), None, "{bad:?}");
    }
}

#[test]
fn one_write_over_the_cap_on_two_building_indexes_fails_both() {
    let (_m, e) = db(12);
    // enough documents that the backfill is still running when the write
    // lands, for both indexes
    for i in 0..3000 {
        e.doc_insert("c", &format!("{i:05}"), &j(r#"{"t":1,"s":1}"#))
            .unwrap();
    }
    e.create_index("c", "t").unwrap();
    e.create_index("c", "s").unwrap();
    let many: Vec<String> = (0..MAX_ENTRIES_PER_DOC + 1)
        .map(|i| i.to_string())
        .collect();
    let many = many.join(",");
    let doc = j(&format!(r#"{{"t":[{many}],"s":[{many}]}}"#));
    match e.doc_upsert("c", "00000", &doc) {
        // both were still building: both fail
        Ok(()) => {
            settle(&e, "c");
            for d in e.indexes("c").unwrap() {
                assert!(matches!(d.state, IndexState::Failed(_)), "{d:?}");
            }
        }
        // one already ready: the write is refused, nothing changes
        Err(DocError::Invalid(_)) => {
            settle(&e, "c");
            assert_exact(&e, "c");
        }
        Err(other) => panic!("{other:?}"),
    }
}
