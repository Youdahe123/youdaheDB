#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use super::*;
use crate::env::dying::{Dying, DyingEnv};
use crate::env::{EnvRef, MemEnv};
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

#[test]
fn crud_round_trip() {
    let (_m, e) = db(1);
    e.doc_insert("users", "1", &j(r#"{"name":"Ada","age":36}"#))
        .unwrap();
    assert_eq!(
        e.doc_get("users", "1").unwrap().unwrap().to_json(),
        r#"{"name":"Ada","age":36}"#
    );
    assert!(matches!(
        e.doc_insert("users", "1", &j("{}")),
        Err(DocError::Conflict)
    ));
    e.doc_replace("users", "1", &j(r#"{"name":"Ada L"}"#))
        .unwrap();
    let p = e
        .doc_patch("users", "1", &j(r#"{"age":37,"name":null}"#))
        .unwrap();
    assert_eq!(p.to_json(), r#"{"age":37}"#);
    assert!(matches!(
        e.doc_replace("users", "2", &j("{}")),
        Err(DocError::NotFound)
    ));
    assert!(matches!(
        e.doc_patch("users", "2", &j("{}")),
        Err(DocError::NotFound)
    ));
    e.doc_upsert("users", "2", &j(r#"{"x":1}"#)).unwrap();
    assert!(e.doc_delete("users", "1").unwrap());
    assert!(!e.doc_delete("users", "1").unwrap());
    assert!(e.doc_get("users", "1").unwrap().is_none());
    assert_eq!(e.collections().unwrap(), vec!["users".to_string()]);
}

#[test]
fn names_ids_and_shapes_are_checked() {
    let (_m, e) = db(2);
    for c in ["", "a b", "a/b", "é", &"x".repeat(65)] {
        assert!(
            matches!(e.doc_insert(c, "1", &j("{}")), Err(DocError::Invalid(_))),
            "{c:?}"
        );
    }
    for id in ["", "a\0b", &"x".repeat(513)] {
        assert!(
            matches!(e.doc_insert("c", id, &j("{}")), Err(DocError::Invalid(_))),
            "{id:?}"
        );
    }
    e.doc_insert("c", &"x".repeat(512), &j("{}")).unwrap();
    e.doc_insert("c", "with/slash and ü", &j("{}")).unwrap();
    for bad in ["[1]", "1", "\"s\"", "null"] {
        assert!(
            matches!(e.doc_insert("c", "z", &j(bad)), Err(DocError::Invalid(_))),
            "{bad}"
        );
        assert!(parse_document(bad).is_err());
    }
    e.doc_insert("c", "p", &j(r#"{"a":1}"#)).unwrap();
    for bad in ["[1]", "null", "\"x\""] {
        assert!(
            matches!(e.doc_patch("c", "p", &j(bad)), Err(DocError::Invalid(_))),
            "{bad}"
        );
    }
    assert_eq!(
        e.doc_get("c", "p").unwrap().unwrap().to_json(),
        r#"{"a":1}"#
    );
}

#[test]
fn the_size_limit_applies_to_the_stored_text() {
    let (_m, e) = db(3);
    // built directly: the parser already refuses text over the limit
    let big = Value::Object(vec![("s".into(), Value::String("a".repeat(MAX_DOC_LEN)))]);
    assert!(matches!(
        e.doc_insert("c", "1", &big),
        Err(DocError::TooLarge(_))
    ));
    assert!(e.doc_get("c", "1").unwrap().is_none());
    let ok = format!(r#"{{"s":"{}"}}"#, "a".repeat(MAX_DOC_LEN - 8 - 64));
    e.doc_insert("c", "1", &j(&ok)).unwrap();
    // a patch that grows it past the limit is refused, and changes nothing
    let grow = format!(r#"{{"t":"{}"}}"#, "b".repeat(100));
    assert!(matches!(
        e.doc_patch("c", "1", &j(&grow)),
        Err(DocError::TooLarge(_))
    ));
    assert!(e.doc_get("c", "1").unwrap().unwrap().get("t").is_none());
}

#[test]
fn documents_are_invisible_to_the_key_value_api() {
    let (_m, e) = db(4);
    e.put("", "empty key").unwrap();
    e.put("\u{1}", "just after the reserved range").unwrap();
    e.put("a", "1").unwrap();
    e.doc_insert("users", "1", &j("{}")).unwrap();
    let keys: Vec<String> = e
        .scan()
        .unwrap()
        .iter()
        .unwrap()
        .map(|r| r.unwrap().0)
        .collect();
    assert_eq!(keys, ["", "\u{1}", "a"]);
    let ranged: Vec<String> = e
        .scan_range(Some(""), Some("b"))
        .unwrap()
        .iter()
        .unwrap()
        .map(|r| r.unwrap().0)
        .collect();
    assert_eq!(ranged, ["", "\u{1}", "a"]);
    assert_eq!(e.scan_prefix("\0").unwrap().iter().unwrap().count(), 0);
    assert_eq!(
        e.scan_range(Some("\0"), Some("\u{1}"))
            .unwrap()
            .iter()
            .unwrap()
            .count(),
        0
    );
    for r in [
        e.put("\0d\0users\u{0}1", "{}"),
        e.delete("\0c\0users"),
        e.put_batch(&[("ok", "1"), ("\0x", "2")]),
        e.get("\0d\0users\u{0}1").map(|_| ()),
    ] {
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
    assert!(
        e.get("ok").unwrap().is_none(),
        "a refused batch writes nothing"
    );
    assert!(e.doc_get("users", "1").unwrap().is_some());
}

#[test]
fn scans_page_in_id_order() {
    let (_m, e) = db(5);
    for id in ["b", "a", "a\u{1}", "c", "aa"] {
        e.doc_insert("t", id, &j("{}")).unwrap();
    }
    e.doc_insert("t2", "a", &j("{}")).unwrap();
    e.doc_insert("t-", "a", &j("{}")).unwrap();
    let ids = |after, n| -> Vec<String> {
        e.doc_scan("t", after, n)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    };
    assert_eq!(ids(None, 100), ["a", "a\u{1}", "aa", "b", "c"]);
    assert_eq!(ids(None, 2), ["a", "a\u{1}"]);
    assert_eq!(ids(Some("a\u{1}"), 2), ["aa", "b"]);
    assert_eq!(ids(Some("c"), 2), Vec::<String>::new());
    assert_eq!(e.collections().unwrap(), ["t", "t-", "t2"]);
}

#[test]
fn racing_inserts_of_one_id_let_exactly_one_win() {
    let (_m, e) = db(6);
    let wins: usize = std::thread::scope(|s| {
        let hs: Vec<_> = (0..8)
            .map(|t| {
                let e = e.clone();
                s.spawn(move || {
                    e.doc_insert("c", "same", &j(&format!(r#"{{"t":{t}}}"#)))
                        .is_ok() as usize
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).sum()
    });
    assert_eq!(wins, 1);
}

#[test]
fn concurrent_patches_lose_no_updates() {
    // each patch adds its own field: a lost update would drop another
    // thread's fields
    let (_m, e) = db(7);
    e.doc_insert("c", "n", &j(r#"{"n":0}"#)).unwrap();
    std::thread::scope(|s| {
        for t in 0..8 {
            let e = e.clone();
            s.spawn(move || {
                for k in 0..50 {
                    e.doc_patch("c", "n", &j(&format!(r#"{{"f{t}_{k}":true}}"#)))
                        .unwrap();
                }
            });
        }
    });
    let Value::Object(m) = e.doc_get("c", "n").unwrap().unwrap() else {
        panic!("not an object")
    };
    assert_eq!(m.len(), 1 + 8 * 50);
}

#[test]
fn racing_first_inserts_register_a_collection_once() {
    for seed in 0..20 {
        let (_m, e) = db(100 + seed);
        std::thread::scope(|s| {
            for t in 0..8 {
                let e = e.clone();
                s.spawn(move || e.doc_insert("fresh", &format!("{t}"), &j("{}")).unwrap());
            }
        });
        assert_eq!(e.collections().unwrap(), ["fresh"]);
        assert_eq!(e.doc_scan("fresh", None, 100).unwrap().len(), 8);
    }
}

// what a crash may leave, op by op
#[derive(Clone, Debug)]
enum Op {
    Insert(&'static str, &'static str, &'static str),
    Replace(&'static str, &'static str, &'static str),
    Patch(&'static str, &'static str, &'static str),
    Delete(&'static str, &'static str),
}

fn run(e: &Engine, op: &Op) -> DocResult<()> {
    match op {
        Op::Insert(c, id, d) => e.doc_insert(c, id, &j(d)),
        Op::Replace(c, id, d) => e.doc_replace(c, id, &j(d)),
        Op::Patch(c, id, d) => e.doc_patch(c, id, &j(d)).map(|_| ()),
        Op::Delete(c, id) => e.doc_delete(c, id).map(|_| ()),
    }
}

fn snapshot(e: &Engine) -> Vec<(String, Vec<(String, String)>)> {
    e.collections()
        .unwrap()
        .into_iter()
        .map(|c| {
            let docs = e
                .doc_scan(&c, None, 1000)
                .unwrap()
                .into_iter()
                .map(|(id, v)| (id, v.to_json()))
                .collect();
            (c, docs)
        })
        .collect()
}

#[test]
fn qa_a_crash_at_every_write_leaves_each_operation_whole() {
    let ops = [
        Op::Insert("a", "1", r#"{"v":1}"#),
        Op::Insert("a", "2", r#"{"v":2}"#),
        Op::Insert("b", "1", r#"{"w":1}"#),
        Op::Replace("a", "1", r#"{"v":10}"#),
        Op::Patch("a", "2", r#"{"v":null,"x":[1,2]}"#),
        Op::Delete("b", "1"),
        Op::Insert("c", "1", r#"{}"#),
    ];
    // every state the database passes through, before and after each op
    let mut states = Vec::new();
    {
        let (_m, e) = db(9);
        states.push(snapshot(&e));
        for op in &ops {
            run(&e, op).unwrap();
            states.push(snapshot(&e));
        }
    }
    for budget in 0..400u64 {
        let m = Arc::new(MemEnv::new(9));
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
        let got = snapshot(&e);
        // acked ops are all there; the one in flight is whole or absent
        let ok = got == states[done] || (!finished && got == states[done + 1]);
        assert!(ok, "budget {budget}, {done} acked: {got:?}");
        if finished {
            return;
        }
    }
    panic!("the workload never ran to completion: raise the budget");
}

fn wide(prefix: &str, n: usize) -> Value {
    Value::Object(
        (0..n)
            .map(|i| {
                (
                    format!("{prefix}{i}"),
                    Value::Number(json::Number::from_i64(0)),
                )
            })
            .collect(),
    )
}

#[test]
fn a_patch_that_would_pass_the_item_limit_is_refused() {
    // each half fits; together they'd be unreadable
    let (_m, e) = db(11);
    e.doc_upsert("c", "w", &wide("a", 99_000)).unwrap();
    assert!(matches!(
        e.doc_patch("c", "w", &wide("b", 99_000)),
        Err(DocError::TooLarge(_))
    ));
    let Value::Object(m) = e.doc_get("c", "w").unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(m.len(), 99_000, "unchanged");
    assert_eq!(e.doc_scan("c", None, 10).unwrap().len(), 1);
}

#[test]
fn a_wide_patch_is_not_quadratic() {
    let (_m, e) = db(12);
    e.doc_upsert("c", "w", &wide("a", 50_000)).unwrap();
    // half overwrite existing keys, half are new
    let mut patch = wide("a", 25_000);
    let Value::Object(m) = &mut patch else {
        panic!()
    };
    m.extend(match wide("b", 25_000) {
        Value::Object(n) => n,
        _ => unreachable!(),
    });
    let t = std::time::Instant::now();
    e.doc_patch("c", "w", &patch).unwrap();
    // quadratic took tens of seconds at this size; generous for debug builds
    assert!(
        t.elapsed() < std::time::Duration::from_secs(10),
        "{:?}",
        t.elapsed()
    );
}

#[test]
fn shape_counts_like_the_parser() {
    for (text, want) in [
        ("{}", (1, 0)),
        ("[]", (1, 0)),
        ("1", (0, 0)),
        (r#"{"a":[1,2,{"b":null}]}"#, (3, 5)),
    ] {
        assert_eq!(j(text).shape(), want, "{text}");
    }
}

#[test]
fn sql_documents_and_schema_reopen() {
    let (env, e) = db(349);
    let sql = |q: &str| j(&e.sql(q, &[]).unwrap());
    sql("create table people (id INTEGER PRIMARY KEY, name TEXT, age INT, active BOOLEAN)");
    sql("INSERT INTO people (id,name,age,active) VALUES (1,'A''da',40,true);");
    sql("INSERT INTO people (id,name,age,active) VALUES (2,'Bob',4,false)");
    assert_eq!(
        sql("SeLeCt name FROM people WHERE age >= 4 AND active = true ORDER BY age LIMIT 1")
            .get("rows"),
        Some(&j(r#"[{"name":"A'da"}]"#))
    );
    assert!(e.sql("UPDATE people SET id=0 WHERE id=1", &[]).is_err());
    assert!(e.sql("DELETE FROM people", &[]).is_err());
    sql("update people set age=null, active=false where id=1");
    assert_eq!(
        e.doc_get("people", "1").unwrap().unwrap().get("age"),
        Some(&Value::Null)
    );
    drop(e);
    let env: EnvRef = env;
    let e = Engine::open_with_env(&env, "db").unwrap();
    assert!(e
        .sql("UPDATE people SET age='bad' WHERE id=1", &[])
        .is_err());
    assert_eq!(
        j(
            &e.sql("select id from people order by age desc limit 1", &[])
                .unwrap()
        )
        .get("rows"),
        Some(&j(r#"[{"id":2}]"#))
    );
    e.sql("delete from people where id=?", &[j("1")]).unwrap();
    assert!(e.doc_get("people", "1").unwrap().is_none());
}

#[test]
fn sql_order_across_pages_and_bound_data() {
    let (_m, e) = db(350);
    for i in 0..600 {
        e.doc_insert("items", &format!("r{i:04}"), &j(&format!(r#"{{"n":{i}}}"#)))
            .unwrap();
    }
    let r = j(&e
        .sql("SELECT n FROM items ORDER BY n DESC LIMIT ?", &[j("2")])
        .unwrap());
    assert_eq!(r.get("rows"), Some(&j(r#"[{"n":599},{"n":598}]"#)));
    assert_eq!(r.get("scanned"), Some(&j("600")));
    let r = j(&e
        .sql(
            "select id from items where id = ?",
            &[Value::String("x' OR 1=1".into())],
        )
        .unwrap());
    assert_eq!(r.get("rows"), Some(&j("[]")));
    assert!(e
        .sql("select id\nfrom items where n = ", &[])
        .unwrap_err()
        .contains("line 2, column"));
    for bad in [
        "",
        "SELECT 🦀",
        "UPDATE items SET n=1",
        "select * from items; delete from items",
        "SELECT id FROM items WHERE id = ?",
        "SELECT * FROM items LIMIT 1001",
    ] {
        assert!(sql::parse(bad, &[]).is_err(), "{bad}");
    }
}

// #129: read-only is decided on the parsed statement. Every write the
// grammar has parses, is refused, and changes nothing; SELECT runs.
#[test]
fn sql_read_only_refuses_every_parsed_write_and_runs_select() {
    use crate::docs::sql::SqlError;
    let (_env, e) = db(351);
    e.sql("CREATE TABLE t (id TEXT PRIMARY KEY, name TEXT)", &[])
        .unwrap();
    e.sql("INSERT INTO t (id,name) VALUES ('a','Ada')", &[])
        .unwrap();
    for w in [
        "CREATE TABLE u (id TEXT PRIMARY KEY)",
        "CREATE TABLE IF NOT EXISTS t (id TEXT PRIMARY KEY)",
        "INSERT INTO t (id,name) VALUES ('b','Bob')",
        "UPDATE t SET name = 'x' WHERE id = 'a'",
        "DELETE FROM t WHERE id = 'a'",
        "  delete from t where id = 'a';",
    ] {
        assert_eq!(e.sql_as(w, &[], true), Err(SqlError::ReadOnly), "{w}");
    }
    // parameters bind before the check, and the write is still refused
    assert_eq!(
        e.sql_as(
            "INSERT INTO t (id,name) VALUES (?,?)",
            &[j(r#""c""#), j(r#""C""#)],
            true
        ),
        Err(SqlError::ReadOnly)
    );
    // a statement that doesn't parse is a plain error, not a refusal
    assert!(matches!(
        e.sql_as("SELECT * FROM t; DELETE FROM t WHERE id = 'a'", &[], true),
        Err(SqlError::Other(_))
    ));
    let rows = j(&e.sql_as("SELECT * FROM t", &[], true).unwrap());
    assert_eq!(rows.get("rows"), Some(&j(r#"[{"id":"a","name":"Ada"}]"#)));
    assert!(e.sql_as("SELECT * FROM u", &[], true).is_err());
    // the same writes run for a read-write caller
    e.sql_as("UPDATE t SET name = 'x' WHERE id = 'a'", &[], false)
        .unwrap();
}

/// Every error about one token names that token's position (#135).
#[test]
fn sql_errors_point_at_the_token() {
    let (_env, e) = db(135);
    let v = [j("1"), j("\"x\"")];
    e.sql("CREATE TABLE people (id TEXT, name TEXT, age INTEGER)", &[])
        .unwrap();
    // `«` marks where the error must point; it isn't part of the statement
    for (marked, params, message) in [
        ("SELECT * FROM «poeple", 0, "unknown table poeple"),
        (
            "DELETE FROM «poeple WHERE id = 'a'",
            0,
            "unknown table poeple",
        ),
        ("SELECT name, «nme FROM people", 0, "unknown column nme"),
        (
            "SELECT * FROM people WHERE «agee > 3",
            0,
            "unknown column agee",
        ),
        (
            "SELECT * FROM people ORDER BY «agee",
            0,
            "unknown column agee",
        ),
        (
            "SELECT name, age, «name FROM people",
            0,
            "duplicate column name",
        ),
        (
            "SELECT * FROM people LIMIT   «5000",
            0,
            "expected LIMIT 0 to 1000",
        ),
        (
            "SELECT * FROM people LIMIT «'5'",
            0,
            "expected integer limit",
        ),
        (
            "SELECT * FROM people WHERE name = «'ada",
            0,
            "expected closing quote",
        ),
        ("SELECT * «FORM people", 0, "expected FROM"),
        (
            "SELECT * FROM people WHERE age = «?",
            0,
            "expected parameter",
        ),
        (
            "SELECT * FROM people WHERE age = ? LIMIT «?",
            2,
            "expected integer limit",
        ),
        (
            "INSERT INTO people (id, age) VALUES ('a', «'old')",
            0,
            "column age requires INTEGER",
        ),
        (
            "INSERT INTO people (id, age) VALUES («?, ?)",
            2,
            "column id requires TEXT",
        ),
        (
            "INSERT INTO people (id, «nme) VALUES ('a', 'x')",
            0,
            "unknown column nme",
        ),
        (
            "INSERT INTO people (id, age, «id) VALUES ('a', 1, 'b')",
            0,
            "duplicate column id",
        ),
        (
            "INSERT INTO «people (age) VALUES (1)",
            0,
            "INSERT requires id",
        ),
        (
            "INSERT INTO people (id, «age) VALUES ('a')",
            0,
            "expected one value per column",
        ),
        (
            "INSERT INTO people (id) VALUES ('a', «2, 3)",
            0,
            "expected one value per column",
        ),
        (
            "INSERT INTO people (id) VALUES («null)",
            0,
            "id must be text or integer",
        ),
        (
            "UPDATE people SET age = «'x' WHERE id = 'a'",
            0,
            "column age requires INTEGER",
        ),
        (
            "UPDATE people SET age = 1, «id = 'b' WHERE id = 'a'",
            0,
            "cannot change the primary key",
        ),
        (
            "UPDATE people SET age = 1 WHERE id = «7",
            0,
            "column id requires TEXT",
        ),
        ("CREATE TABLE «people (id TEXT)", 0, "people already exists"),
        (
            "CREATE TABLE «t (name TEXT)",
            0,
            "declare an id TEXT or INTEGER column",
        ),
        (
            "CREATE TABLE t (id TEXT, x «BLOB)",
            0,
            "expected TEXT, INTEGER, REAL, BOOLEAN or JSON",
        ),
        (
            "CREATE TABLE t (id TEXT, «x TEXT PRIMARY KEY)",
            0,
            "expected id as primary key",
        ),
        (
            "CREATE TABLE t (id TEXT, x TEXT, «x REAL)",
            0,
            "duplicate column x",
        ),
        // columns count characters, and start over on each line
        (
            "SELECT * FROM people WHERE name = 'é😀' «ORDR BY age",
            0,
            "expected end of statement",
        ),
        (
            "SELECT *\n  FROM people\n WHERE name = '😀' AND «agee = 1",
            0,
            "unknown column agee",
        ),
    ] {
        let (before, after) = marked.split_once('«').unwrap();
        let line = before.matches('\n').count() + 1;
        let column = before.rsplit('\n').next().unwrap().chars().count() + 1;
        let error = e
            .sql(&format!("{before}{after}"), &v[..params])
            .unwrap_err();
        assert_eq!(
            error,
            format!("line {line}, column {column}: {message}"),
            "{marked}"
        );
    }
}

/// Which error wins when a statement has two, and what carries no position.
#[test]
fn sql_error_order_and_unpositioned_errors() {
    use crate::docs::sql::SqlError;
    let (_env, e) = db(136);
    e.sql("CREATE TABLE t (id TEXT, n INTEGER)", &[]).unwrap();
    for (q, want) in [
        // unknown columns before duplicates, and types before the key check
        (
            "SELECT n, n, x FROM t",
            "line 1, column 14: unknown column x",
        ),
        (
            "SELECT id, id FROM t",
            "line 1, column 12: duplicate column id",
        ),
        (
            "UPDATE t SET id = 1 WHERE id = 'a'",
            "line 1, column 19: column id requires TEXT",
        ),
        // the table before its columns
        ("SELECT x FROM u", "line 1, column 15: unknown table u"),
    ] {
        assert_eq!(e.sql(q, &[]).unwrap_err(), want, "{q}");
    }
    assert_eq!(
        e.sql("SELECT * FROM t", &[j("1")]).unwrap_err(),
        "expected fewer parameters"
    );
    let long = "n".repeat(65);
    for (q, want) in [
        (
            format!("SELECT * FROM t WHERE {long} = 1"),
            "line 1, column 23: expected identifier up to 64 bytes",
        ),
        (
            "UPDATE t SET n = 1, n = 2 WHERE id = 'a'".into(),
            "line 1, column 21: duplicate column n",
        ),
    ] {
        assert_eq!(e.sql(&q, &[]).unwrap_err(), want, "{q}");
    }
    let empty = e.sql("DELETE FROM t WHERE id = ''", &[]).unwrap_err();
    assert!(empty.starts_with("line 1, column 26: "), "{empty}");
    // a limit on a list points at the item over it
    let many = |item: &str, sep: &str, n| vec![item; n].join(sep);
    assert_eq!(
        e.sql(&format!("SELECT {} FROM t", many("n", ", ", 129)), &[])
            .unwrap_err(),
        "line 1, column 392: expected at most 128 items"
    );
    assert_eq!(
        e.sql(
            &format!("SELECT * FROM t WHERE {}", many("n=1", " AND ", 33)),
            &[]
        )
        .unwrap_err(),
        "line 1, column 279: expected at most 32 conditions"
    );
    // read-only is decided before anything the statement names is checked
    for q in [
        "CREATE TABLE u (id TEXT, id INT)",
        "INSERT INTO nope (x) VALUES (1)",
    ] {
        assert_eq!(e.sql_as(q, &[], true), Err(SqlError::ReadOnly), "{q}");
    }
}

#[test]
fn a_select_stops_at_the_page_where_it_is_cancelled() {
    let (_m, e) = db(135);
    for i in 0..600 {
        e.doc_insert("t", &format!("{i:04}"), &j(r#"{"n":1}"#))
            .unwrap();
    }
    let asked = std::cell::Cell::new(0);
    let run = |stop_at: usize| {
        asked.set(0);
        e.sql_until("SELECT * FROM t WHERE n = 2", &[], true, &|| {
            asked.set(asked.get() + 1);
            asked.get() == stop_at
        })
    };
    assert!(run(0).unwrap().contains(r#""scanned":600"#));
    assert_eq!(asked.get(), 4); // pages of 256, 256 and 88, then an empty one
    assert_eq!(
        run(2),
        Err(crate::docs::sql::SqlError::Other("query cancelled".into()))
    );
    assert_eq!(asked.get(), 2);
}

#[test]
fn a_sql_write_never_asks_whether_it_was_cancelled() {
    let (_m, e) = db(136);
    for s in [
        "CREATE TABLE t (id TEXT PRIMARY KEY, n INTEGER)",
        "INSERT INTO t (id, n) VALUES ('a', 1)",
        "UPDATE t SET n = 2 WHERE id = 'a'",
        "DELETE FROM t WHERE id = 'a'",
    ] {
        e.sql_until(s, &[], false, &|| panic!("asked during {s}"))
            .unwrap();
    }
}
