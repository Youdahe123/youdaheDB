//! Adversarial QA for positions in SQL errors (#135): whatever the text
//! looks like, an error never panics, never slices off a char boundary, and
//! points at a real token of the statement or at its end.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use youdaheDB::docs::sql::SqlError;
use youdaheDB::json::{parse, Value};
use youdaheDB::Engine;

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn engine() -> (TestDir, Engine) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = TestDir(std::env::temp_dir().join(format!(
        "ydb-qa-sql-errors-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    let _ = std::fs::remove_dir_all(&d.0);
    std::fs::create_dir_all(&d.0).unwrap();
    let e = Engine::open(d.0.join("db").to_str().unwrap()).unwrap();
    e.sql("CREATE TABLE t (id TEXT, a TEXT, n INTEGER)", &[])
        .unwrap();
    (d, e)
}

fn j(s: &str) -> Value {
    parse(s, Default::default()).unwrap()
}

/// `line L, column C: msg` split up, if the error has a position.
fn position(error: &str) -> Option<(usize, usize, &str)> {
    let (line, rest) = error.strip_prefix("line ")?.split_once(", column ")?;
    let (column, msg) = rest.split_once(": ")?;
    Some((line.parse().ok()?, column.parse().ok()?, msg))
}

/// The byte a position names. Independent of the parser's own arithmetic:
/// it walks the characters. None if the statement has no such place.
fn byte_at(q: &str, line: usize, column: usize) -> Option<usize> {
    let (mut l, mut c) = (1, 1);
    for (i, ch) in q.char_indices() {
        if (l, c) == (line, column) {
            return Some(i);
        }
        if ch == '\n' {
            (l, c) = (l + 1, 1);
        } else {
            c += 1;
        }
    }
    ((l, c) == (line, column)).then_some(q.len())
}

/// Runs `q`; checks any position against what the message says is there.
fn check(e: &Engine, q: &str, params: &[Value]) -> Result<String, String> {
    let r = catch_unwind(AssertUnwindSafe(|| e.sql(q, params)))
        .unwrap_or_else(|_| panic!("panicked on {q:?}"));
    let Err(error) = &r else { return r };
    let Some((line, column, msg)) = position(error) else {
        return r;
    };
    let at = byte_at(q, line, column)
        .unwrap_or_else(|| panic!("{error:?} is outside the statement {q:?}"));
    let rest = &q[at..];
    assert!(
        !rest.starts_with(char::is_whitespace),
        "{error:?} points at a space in {q:?}"
    );
    let named = ["unknown column ", "unknown table ", "duplicate column "]
        .iter()
        .find_map(|p| msg.strip_prefix(p));
    if let Some(name) = named {
        assert!(rest.starts_with(name), "{error:?} isn't at {name} in {q:?}");
    }
    let first = match msg {
        "expected closing quote" => Some('\''),
        "expected parameter" => Some('?'),
        _ => None,
    };
    if let Some(c) = first {
        assert!(rest.starts_with(c), "{error:?} isn't at {c} in {q:?}");
    }
    if msg == "expected LIMIT 0 to 1000" || msg == "expected integer limit" {
        let before = q[..at].trim_end().to_ascii_uppercase();
        assert!(before.ends_with("LIMIT"), "{error:?} in {q:?}");
    }
    r
}

const VALID: &[(&str, &[&str])] = &[
    (
        "CREATE TABLE IF NOT EXISTS t (id TEXT PRIMARY KEY, a TEXT);",
        &[],
    ),
    (
        "INSERT INTO t (id, a, n) VALUES ('é😀''x', '日本\r\n語', -1.5e3)",
        &[],
    ),
    ("UPDATE t SET a = 'ß\u{301}', n = NULL WHERE id = '😀'", &[]),
    ("DELETE\u{a0}FROM\u{3000}t\u{2028}WHERE id = 'ü';", &[]),
    (
        "SELECT id, a\r\n\tFROM t\n WHERE a <> '😀' AND n >= ?\r\n ORDER BY n DESC LIMIT ?",
        &["3", "10"],
    ),
];

#[test]
fn truncation_at_every_char_boundary() {
    let (_d, e) = engine();
    for (q, params) in VALID {
        let params: Vec<Value> = params.iter().map(|p| j(p)).collect();
        for i in (0..=q.len()).filter(|i| q.is_char_boundary(*i)) {
            for n in 0..=params.len() {
                let _ = check(&e, &q[..i], &params[..n]);
                let _ = check(&e, &q[i..], &params[..n]);
            }
        }
    }
}

#[test]
fn hostile_characters_inserted_everywhere() {
    let (_d, e) = engine();
    let junk = [
        "\0",
        "\t",
        "\r",
        "\r\n",
        "\n",
        "'",
        "''",
        "\"",
        "?",
        ";",
        ",",
        "(",
        "é",
        "😀",
        "\u{301}",
        "\u{200d}",
        "\u{a0}",
        "\u{85}",
        "\u{2028}",
        "\u{3000}",
        "\u{feff}",
        "-",
        "e",
        "\u{10ffff}",
        "İ",
        "ſ",
        "K",
        " zz ",
    ];
    for (q, params) in VALID {
        let params: Vec<Value> = params.iter().map(|p| j(p)).collect();
        for i in (0..=q.len()).filter(|i| q.is_char_boundary(*i)) {
            for x in junk {
                let _ = check(&e, &format!("{}{x}{}", &q[..i], &q[i..]), &params);
                // and in place of the character there
                if let Some(c) = q[i..].chars().next() {
                    let after = &q[i + c.len_utf8()..];
                    let _ = check(&e, &format!("{}{x}{after}", &q[..i]), &params);
                }
            }
        }
    }
}

#[test]
fn random_token_soup() {
    let (_d, e) = engine();
    let tokens = [
        "SELECT",
        "FROM",
        "WHERE",
        "ORDER BY",
        "LIMIT",
        "INSERT INTO",
        "VALUES",
        "UPDATE",
        "SET",
        "DELETE",
        "CREATE TABLE",
        "AND",
        "t",
        "a",
        "n",
        "id",
        "nope",
        "t2",
        "*",
        ",",
        "(",
        ")",
        "=",
        "<",
        "<=",
        "?",
        "'x'",
        "'é😀'",
        "'open",
        "5",
        "-1e9",
        "1001",
        "NULL",
        "true",
        "TEXT",
        "PRIMARY KEY",
        ";",
        "\0",
        "é",
        "\u{feff}",
    ];
    let gaps = [" ", "\n", "\r\n", "\t", "\u{3000}", "\u{85}", ""];
    let params = [j("1"), j("\"x\""), j("null"), j("[1]"), j("{\"a\":1}")];
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut pick = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as usize % n
    };
    for _ in 0..60_000 {
        let start = [
            "SELECT * FROM t",
            "SELECT",
            "INSERT INTO t (id",
            "UPDATE t SET",
            "",
        ][pick(5)];
        let mut q = start.to_string();
        for _ in 0..pick(14) {
            q.push_str(gaps[pick(gaps.len())]);
            q.push_str(tokens[pick(tokens.len())]);
        }
        let _ = check(&e, &q, &params[..pick(params.len() + 1)]);
    }
}

#[test]
fn exact_positions_on_awkward_text() {
    let (_d, e) = engine();
    let p = [j("\"x\""), j("5"), j("\"bad\""), j("\"\""), j("[1]")];
    // `«` marks the place and isn't part of the statement
    for (marked, params, msg) in [
        (
            "«",
            &p[..0],
            "expected SELECT, INSERT, UPDATE, DELETE or CREATE TABLE",
        ),
        (
            " \r\n\t«",
            &p[..0],
            "expected SELECT, INSERT, UPDATE, DELETE or CREATE TABLE",
        ),
        (
            "«\u{feff}SELECT * FROM t",
            &p[..0],
            "expected SELECT, INSERT, UPDATE, DELETE or CREATE TABLE",
        ),
        ("SELECT * FROM t«\0", &p[..0], "expected end of statement"),
        (
            "SELECT * FROM t; «SELECT * FROM t",
            &p[..0],
            "expected end of statement",
        ),
        (
            "SELECT *\r\nFROM t\r\nWHERE\t\t«zz = 1",
            &p[..0],
            "unknown column zz",
        ),
        ("SELECT *\rFROM «zz", &p[..0], "unknown table zz"),
        (
            "SELECT\u{3000}*\u{2028}FROM\u{a0}«zz",
            &p[..0],
            "unknown table zz",
        ),
        (
            "SELECT * FROM t WHERE a = 'x\ny😀' AND «zz = 1",
            &p[..0],
            "unknown column zz",
        ),
        (
            "SELECT * FROM t WHERE a = «'it''s\n😀 ",
            &p[..0],
            "expected closing quote",
        ),
        (
            "SELECT * FROM t WHERE a = «'it''",
            &p[..0],
            "expected closing quote",
        ),
        (
            "SELECT * FROM t WHERE a = «-",
            &p[..0],
            "expected literal or ?",
        ),
        (
            "SELECT * FROM t WHERE a = «é",
            &p[..0],
            "expected literal or ?",
        ),
        (
            "SELECT * FROM t WHERE a = ? AND n = ? AND «zz = ?",
            &p[..3],
            "unknown column zz",
        ),
        (
            "SELECT * FROM t WHERE a = ? AND n = «?",
            &p[..1],
            "expected parameter",
        ),
        (
            "INSERT INTO t (id, a, n) VALUES (?, '😀', «?)",
            &[p[0].clone(), p[2].clone()],
            "column n requires INTEGER",
        ),
        (
            "INSERT INTO t (id, n, a) VALUES (?, ?, «?)",
            &[p[0].clone(), p[1].clone(), p[4].clone()],
            "column a requires TEXT",
        ),
        (
            "UPDATE t SET n = «? WHERE id = ?",
            &[p[2].clone(), p[0].clone()],
            "column n requires INTEGER",
        ),
        (
            "UPDATE t SET n = ? WHERE id = «?",
            &[p[1].clone(), p[1].clone()],
            "column id requires TEXT",
        ),
        (
            "UPDATE t SET a = 'é', «a = 'b' WHERE id = 'x'",
            &p[..0],
            "duplicate column a",
        ),
        (
            "CREATE TABLE u (id TEXT, «id INT)",
            &p[..0],
            "duplicate column id",
        ),
        (
            "INSERT INTO t (id, «a, n) VALUES (?)",
            &p[..1],
            "expected one value per column",
        ),
        (
            "INSERT INTO t (id) VALUES (?, «?, ?)",
            &p[..3],
            "expected one value per column",
        ),
    ] {
        let (before, after) = marked.split_once('«').unwrap();
        let line = before.matches('\n').count() + 1;
        let column = before.rsplit('\n').next().unwrap().chars().count() + 1;
        let error = check(&e, &format!("{before}{after}"), params).unwrap_err();
        assert_eq!(
            error,
            format!("line {line}, column {column}: {msg}"),
            "{marked:?}"
        );
    }
    // an id the document layer refuses, as a literal and as a parameter
    let long = format!("'{}'", "é".repeat(2000));
    for (q, params) in [
        ("DELETE FROM t WHERE id = ''", &p[..0]),
        ("DELETE FROM t WHERE id = ?", &p[3..4]),
        ("DELETE FROM t WHERE id = 'a\0b'", &p[..0]),
        (&format!("DELETE FROM t WHERE id = {long}"), &p[..0]),
    ] {
        let error = check(&e, q, params).unwrap_err();
        assert!(error.starts_with("line 1, column 26: "), "{error}");
        assert!(error.contains("document id"), "{error}");
    }
}

#[test]
fn names_at_the_length_limit() {
    let (_d, e) = engine();
    let name = "x".repeat(64);
    assert_eq!(
        check(&e, &format!("SELECT {name} FROM t"), &[]).unwrap_err(),
        format!("line 1, column 8: unknown column {name}")
    );
    for n in [65, 60_000] {
        assert_eq!(
            check(&e, &format!("SELECT {} FROM t", "x".repeat(n)), &[]).unwrap_err(),
            "line 1, column 8: expected identifier up to 64 bytes"
        );
    }
    // the text limit carries no position, at the boundary either side
    let pad = " ".repeat(65536 - "SELECT * FROM zz".len());
    assert_eq!(
        check(&e, &format!("{pad}SELECT * FROM zz"), &[]).unwrap_err(),
        format!("line 1, column {}: unknown table zz", pad.len() + 15)
    );
    assert_eq!(
        check(&e, &format!("{pad} SELECT * FROM zz"), &[]).unwrap_err(),
        "SQL exceeds 64 KiB"
    );
}

/// Every write that parses is ReadOnly, whatever else is wrong with it, and
/// it changes nothing; one that doesn't parse reports its syntax error.
#[test]
fn read_only_comes_before_semantic_errors() {
    let (_d, e) = engine();
    e.sql("INSERT INTO t (id, a) VALUES ('k', 'v')", &[])
        .unwrap();
    for q in [
        "CREATE TABLE t (id TEXT)",
        "CREATE TABLE u (a TEXT)",
        "CREATE TABLE u (id TEXT, id TEXT)",
        "INSERT INTO nope (id) VALUES ('a')",
        "INSERT INTO t (zz) VALUES ('a')",
        "INSERT INTO t (id, id) VALUES ('a', 'b')",
        "INSERT INTO t (id) VALUES (NULL)",
        "INSERT INTO t (a) VALUES ('😀')",
        "UPDATE t SET id = 'b' WHERE id = 'k'",
        "UPDATE t SET n = 'bad' WHERE id = 5",
        "UPDATE nope SET a = 1 WHERE id = 'k'",
        "DELETE FROM nope WHERE id = 'k'",
        "DELETE FROM t WHERE id = ''",
        "DELETE FROM t WHERE id = 'k'",
    ] {
        assert_eq!(e.sql_as(q, &[], true), Err(SqlError::ReadOnly), "{q}");
    }
    assert_eq!(
        e.sql_as("DELETE FROM t WHERE id = 'k", &[], true),
        Err(SqlError::Other(
            "line 1, column 26: expected closing quote".into()
        ))
    );
    assert_eq!(
        e.sql_as("SELECT zz FROM t", &[], true),
        Err(SqlError::Other(
            "line 1, column 8: unknown column zz".into()
        ))
    );
    assert!(e.sql("SELECT * FROM t", &[]).unwrap().contains("\"k\""));
}
