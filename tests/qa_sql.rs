//! Adversarial QA for SQL over documents (kind::SQL 0x30) and
//! GRAPH_TRAVERSE on the wire: untrusted statements, parameters, limits
//! and frames must never panic, must stay bounded in time, and must not
//! reach keys outside the addressed table.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use youdaheDB::client::Client;
use youdaheDB::env::std_env;
use youdaheDB::json::{parse, Value};
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{self, kind, Request, Response, HEADER_LEN};
use youdaheDB::Engine;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ydb-qa-sql-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TestDir(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn engine() -> (TestDir, Engine) {
    let d = TestDir::new();
    let e = Engine::open(d.0.join("db").to_str().unwrap()).unwrap();
    (d, e)
}

fn j(s: &str) -> Value {
    parse(s, Default::default()).unwrap()
}

// every statement must answer (Ok or Err) quickly and never panic
fn bounded(e: &Engine, q: &str, params: &[Value]) -> Result<String, String> {
    let t = Instant::now();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| e.sql(q, params)));
    let el = t.elapsed();
    let short: String = q.chars().take(60).collect();
    let r = r.unwrap_or_else(|_| panic!("panicked on {short:?}"));
    assert!(el < Duration::from_secs(2), "{short:?} took {el:?}");
    r
}

#[test]
fn malformed_statements_error_without_panicking() {
    let (_d, e) = engine();
    e.sql("CREATE TABLE t (id TEXT PRIMARY KEY, a TEXT, n INT)", &[])
        .unwrap();
    let bad = [
        "",
        ";",
        "SELECT",
        "SELECT * FROM",
        "SELECT * FROM t WHERE",
        "SELECT * FROM t WHERE a = 'unterminated",
        "SELECT * FROM t WHERE a = '",
        "SELECT * FROM t WHERE a = 'é",
        "SELECT * FROM té",
        "SELECT * FROM t\u{0}",
        "SELECTé * FROM t",
        "SELECT * FROM t WHERE a = 'x' AND",
        "SELECT * FROM t ORDER",
        "SELECT * FROM t ORDER BY",
        "SELECT * FROM t LIMIT",
        "SELECT * FROM t LIMIT -1",
        "SELECT * FROM t LIMIT 1001",
        "SELECT * FROM t LIMIT 99999999999999999999999999",
        "SELECT * FROM t LIMIT 18446744073709551616",
        "SELECT * FROM t LIMIT 1e3",
        "SELECT * FROM t LIMIT 1.0",
        "SELECT * FROM t LIMIT 1e999999999999999999",
        "SELECT * FROM t LIMIT 'x'",
        "SELECT * FROM t LIMIT NULL",
        "SELECT * FROM t LIMIT ?",
        "SELECT * FROM t WHERE n = 1e99999999999999999999999",
        "SELECT * FROM t WHERE n = --1",
        "SELECT * FROM t WHERE n = 1-2",
        "SELECT * FROM t WHERE n = .5",
        "SELECT * FROM t WHERE n = -",
        "SELECT * FROM t; SELECT * FROM t",
        "SELECT * FROM t -- comment",
        "SELECT * FROM t /* c */",
        "INSERT INTO t (id) VALUES ('a'); DROP TABLE t",
        "INSERT INTO t (id, a) VALUES ('a')",
        "INSERT INTO t (id) VALUES ('a', 'b')",
        "INSERT INTO t (id, id) VALUES ('a', 'b')",
        "INSERT INTO t (id) VALUES (?)",
        "INSERT INTO t (id) VALUES ('')",
        "INSERT INTO t (id) VALUES ('a\u{0}b')",
        "INSERT INTO t (id, a) VALUES ('ok', 5)",
        "INSERT INTO t (id, zz) VALUES ('ok', 'x')",
        "UPDATE t SET id = 'x' WHERE id = 'a'",
        "UPDATE t SET a = 'x'",
        "UPDATE t SET a = 'x' WHERE a = 'a'",
        "DELETE FROM t",
        "DELETE FROM t WHERE id > 'a'",
        "DELETE FROM t WHERE id = 'a' OR 1=1",
        "CREATE TABLE t (id TEXT)",
        "CREATE TABLE u (a TEXT)",
        "CREATE TABLE u (id BLOB)",
        "CREATE TABLE u (a TEXT PRIMARY KEY)",
        "CREATE TABLE u (id TEXT, id INT)",
        "DROP TABLE t",
        "\u{feff}SELECT * FROM t",
        "SELECT * FROM t WHERE a = '\u{1F600}' AND n >= 1 ORDER BY a DESC LIMIT 0 extra",
    ];
    for q in bad {
        assert!(bounded(&e, q, &[]).is_err(), "accepted {q:?}");
    }
    // the table survives every attempt
    assert_eq!(
        j(&e.sql("SELECT * FROM t", &[]).unwrap()).get("rows"),
        Some(&Value::Array(vec![]))
    );
}

#[test]
fn unicode_and_quotes_round_trip_exactly() {
    let (_d, e) = engine();
    e.sql("CREATE TABLE t (id TEXT PRIMARY KEY, a TEXT)", &[])
        .unwrap();
    let tricky = "é\u{1F600}'\"\\\n\t\u{0}\u{7f}' OR '1'='1";
    let lit = tricky.replace('\'', "''");
    e.sql(&format!("INSERT INTO t (id, a) VALUES ('k', '{lit}')"), &[])
        .unwrap();
    let r = j(&e
        .sql(&format!("SELECT a FROM t WHERE a = '{lit}'"), &[])
        .unwrap());
    let Some(Value::Array(rows)) = r.get("rows") else {
        panic!("{r:?}")
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("a"), Some(&Value::String(tricky.into())));
    // parameters are values, never SQL
    let r = j(&e
        .sql(
            "SELECT * FROM t WHERE a = ?",
            &[Value::String("x' OR '1'='1".into())],
        )
        .unwrap());
    assert_eq!(r.get("rows"), Some(&Value::Array(vec![])));
}

#[test]
fn huge_and_pathological_statements_stay_bounded() {
    let (_d, e) = engine();
    e.sql("CREATE TABLE t (id TEXT PRIMARY KEY, a TEXT)", &[])
        .unwrap();
    // just over 64 KiB
    let q = format!("SELECT * FROM t{}", " ".repeat(65536));
    assert!(bounded(&e, &q, &[]).is_err());
    // just under: 64 KiB of whitespace is fine
    let q = format!("SELECT * FROM t{}", " ".repeat(65000));
    assert!(bounded(&e, &q, &[]).is_ok());
    // a 64 KiB string literal made of escaped quotes
    let q = format!("SELECT * FROM t WHERE a = '{}'", "''".repeat(32000));
    assert!(bounded(&e, &q, &[]).is_ok());
    // unterminated 64 KiB literal
    let q = format!("SELECT * FROM t WHERE a = '{}", "''".repeat(32000));
    assert!(bounded(&e, &q, &[]).is_err());
    // many columns, many conditions, many params
    let q = format!("SELECT {} FROM t", vec!["a"; 5000].join(","));
    assert!(bounded(&e, &q, &[]).is_err());
    let q = format!(
        "SELECT * FROM t WHERE {}",
        vec!["a = 'x'"; 5000].join(" AND ")
    );
    assert!(bounded(&e, &q, &[]).is_err());
    let params = vec![Value::Null; 100_000];
    assert!(bounded(&e, "SELECT * FROM t", &params).is_err());
    // long digit strings and unicode-heavy statements
    let q = format!("SELECT * FROM t WHERE a = {}", "9".repeat(60000));
    assert!(bounded(&e, &q, &[]).is_ok());
    let q = format!("SELECT * FROM t WHERE a = '{}'", "\u{1F600}".repeat(16000));
    assert!(bounded(&e, &q, &[]).is_ok());
    let q = "\u{1F600}".repeat(16000);
    assert!(bounded(&e, &q, &[]).is_err());
    let q = format!("SELECT * FROM t\n{}\u{1F600}", "\n".repeat(60000));
    assert!(bounded(&e, &q, &[]).is_err());
    // overlong identifier
    let q = format!("SELECT * FROM {}", "a".repeat(65));
    assert!(bounded(&e, &q, &[]).is_err());
}

#[test]
fn deeply_nested_parameters_are_refused_or_bounded() {
    let (_d, e) = engine();
    e.sql("CREATE TABLE t (id TEXT PRIMARY KEY, a JSON)", &[])
        .unwrap();
    // build a 200-deep array value directly (bypassing the JSON parser)
    let mut v = Value::Null;
    for _ in 0..200 {
        v = Value::Array(vec![v]);
    }
    let r = bounded(&e, "INSERT INTO t (id, a) VALUES ('deep', ?)", &[v.clone()]);
    assert!(r.is_err(), "stored a 200-deep document: {r:?}");
    let r = bounded(&e, "SELECT * FROM t WHERE a = ?", &[v]);
    assert!(r.is_ok());
}

#[test]
fn sql_cannot_reach_system_or_other_collections_keys() {
    let (_d, e) = engine();
    e.put("secret", "s3cr3t").unwrap();
    e.doc_insert("other", "x", &j(r#"{"v":1}"#)).unwrap();
    e.sql("CREATE TABLE t (id TEXT PRIMARY KEY, a TEXT)", &[])
        .unwrap();
    for id in [
        "../other/x",
        "../../secret",
        "\u{0}sql\u{0}t",
        "x/../../other",
        " ",
        "/",
    ] {
        let p = [Value::String(id.into())];
        let _ = bounded(&e, "INSERT INTO t (id, a) VALUES (?, 'pwn')", &p);
        let _ = bounded(&e, "UPDATE t SET a = 'pwn' WHERE id = ?", &p);
        let _ = bounded(&e, "DELETE FROM t WHERE id = ?", &p);
    }
    assert_eq!(e.get("secret").unwrap().as_deref(), Some("s3cr3t"));
    let other = e.doc_get("other", "x").unwrap().unwrap();
    assert_eq!(other.get("v"), Some(&j("1")));
    // no table name can escape an identifier
    for t in ["other/x", "../secret", "t\u{0}x", "sql\u{0}t"] {
        assert!(bounded(&e, &format!("SELECT * FROM {t}"), &[]).is_err());
    }
}

fn start() -> (TestDir, Engine, Server) {
    let (d, e) = engine();
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    let s = Server::start(e.clone(), &std_env(), cfg).unwrap();
    (d, e, s)
}

fn frame(kind: u8, id: u32, body: &[u8]) -> Vec<u8> {
    let mut f = ((body.len() + HEADER_LEN) as u32).to_le_bytes().to_vec();
    f.push(kind);
    f.push(0);
    f.extend(id.to_le_bytes());
    f.extend(body);
    f
}

fn connect(s: &Server) -> TcpStream {
    let mut t = TcpStream::connect_timeout(&s.local_addr(), Duration::from_secs(2)).unwrap();
    t.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let hello = Request::Hello {
        min_version: 3,
        max_version: 3,
        capabilities: 0,
        mechanism: "NONE".into(),
    }
    .encode(0);
    t.write_all(&hello).unwrap();
    assert!(matches!(recv(&mut t).unwrap().1, Response::Welcome { .. }));
    t
}

fn recv(s: &mut TcpStream) -> io::Result<(u32, Response)> {
    let f = wire::read_frame(s, u32::MAX)?;
    Ok((f.id, Response::decode(f.kind, &f.body)?))
}

fn s(b: &mut Vec<u8>, x: &str) {
    b.extend((x.len() as u32).to_le_bytes());
    b.extend(x.as_bytes());
}

fn alive(srv: &Server) {
    let mut c = Client::connect(srv.local_addr()).unwrap();
    c.ping().unwrap();
}

#[test]
fn sql_frames_with_lying_lengths_never_crash() {
    let (_d, _e, srv) = start();
    let bodies: Vec<Vec<u8>> = vec![
        vec![],
        vec![0xff, 0xff, 0xff, 0xff],
        {
            let mut b = vec![];
            s(&mut b, "SELECT 1");
            b.extend(u32::MAX.to_le_bytes());
            b
        },
        {
            let mut b = vec![];
            b.extend(0x7fff_ffffu32.to_le_bytes());
            b.extend(b"SELECT");
            b
        },
        {
            let mut b = vec![];
            s(&mut b, "SELECT * FROM t");
            s(&mut b, "[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[");
            b
        },
        {
            let mut b = vec![];
            s(&mut b, "SELECT * FROM t");
            s(&mut b, &"[".repeat(100_000));
            b
        },
        {
            let mut b = vec![];
            s(&mut b, "SELECT * FROM t");
            s(&mut b, "{}");
            b
        },
        {
            let mut b = vec![];
            b.extend(2u32.to_le_bytes());
            b.extend([0xc3, 0x28]); // invalid UTF-8
            s(&mut b, "[]");
            b
        },
        {
            let mut b = vec![];
            s(&mut b, &"x".repeat(70_000));
            s(&mut b, "[]");
            b
        },
        {
            let mut b = vec![];
            s(&mut b, "SELECT * FROM t");
            s(&mut b, "[]");
            b.push(0); // trailing junk
            b
        },
    ];
    for (i, body) in bodies.iter().enumerate() {
        let mut t = connect(&srv);
        t.write_all(&frame(kind::SQL, 7, body)).unwrap();
        match recv(&mut t) {
            Ok((_, Response::Error { .. })) => {}
            Ok((_, other)) => panic!("body {i}: expected an error, got {other:?}"),
            Err(_) => {} // the server may close a malformed connection
        }
        alive(&srv);
    }
}

fn traverse_body(n_hops: u8, limits: [u32; 4], trailing: &[u8]) -> Vec<u8> {
    let mut b = vec![];
    s(&mut b, "g");
    s(&mut b, "a");
    b.push(n_hops);
    for _ in 0..n_hops {
        b.push(0);
        b.push(0);
    }
    b.push(1); // bfs
    b.push(0); // no filter
    for l in limits {
        b.extend(l.to_le_bytes());
    }
    b.extend(trailing);
    b
}

#[test]
fn graph_traverse_garbage_and_over_cap_limits() {
    let (_d, e, srv) = start();
    let empty = j("{}");
    e.graph_add_node("g", "a", &empty).unwrap();
    for i in 0..300 {
        let n = format!("n{i}");
        e.graph_add_node("g", &n, &empty).unwrap();
        e.graph_add_edge("g", "a", "L", &n, &empty).unwrap();
        e.graph_add_edge("g", &n, "L", "a", &empty).unwrap();
    }
    // over-cap and garbage limits: always clamped, always answered
    for limits in [
        [u32::MAX; 4],
        [0; 4],
        [1, 0, u32::MAX, 1],
        [u32::MAX, 1, 0, u32::MAX],
    ] {
        let mut t = connect(&srv);
        let st = Instant::now();
        t.write_all(&frame(
            kind::GRAPH_TRAVERSE,
            1,
            &traverse_body(8, limits, &[]),
        ))
        .unwrap();
        let (_, r) = recv(&mut t).unwrap();
        assert!(st.elapsed() < Duration::from_secs(5), "{limits:?}");
        match r {
            Response::Traversal(rep) => {
                assert!(rep.max_visits <= youdaheDB::server::TRAVERSE_MAX_VISITS);
                assert!(rep.max_results <= youdaheDB::server::TRAVERSE_MAX_RESULTS);
                assert!(rep.timeout_ms <= youdaheDB::server::TRAVERSE_TIMEOUT_MS);
                assert!(rep.max_result_bytes <= youdaheDB::server::TRAVERSE_MAX_RESULT_BYTES);
            }
            other => panic!("{limits:?}: {other:?}"),
        }
    }
    // malformed: hop counts, way/mode bytes, truncation, trailing junk,
    // lying string lengths, oversized frame prefix
    let mut bad: Vec<Vec<u8>> = vec![
        traverse_body(0, [0; 4], &[]),
        traverse_body(255, [0; 4], &[]),
        traverse_body(1, [0; 4], &[1, 2, 3]),
    ];
    let full = traverse_body(2, [0; 4], &[]);
    for cut in 0..full.len() {
        bad.push(full[..cut].to_vec());
    }
    let mut w = traverse_body(1, [0; 4], &[]);
    w[4 + 1 + 4 + 1 + 1] = 9; // way byte
    bad.push(w);
    let mut lying = vec![];
    lying.extend(u32::MAX.to_le_bytes());
    bad.push(lying);
    for (i, body) in bad.iter().enumerate() {
        let mut t = connect(&srv);
        t.write_all(&frame(kind::GRAPH_TRAVERSE, 2, body)).unwrap();
        match recv(&mut t) {
            Ok((_, Response::Error { .. })) | Err(_) => {}
            Ok((_, other)) => panic!("bad body {i}: {other:?}"),
        }
    }
    // a length prefix far over the frame cap: refused, never allocated
    let mut t = connect(&srv);
    let mut f = u32::MAX.to_le_bytes().to_vec();
    f.extend([kind::GRAPH_TRAVERSE, 0, 0, 0, 0, 0]);
    t.write_all(&f).unwrap();
    let mut buf = [0u8; 256];
    let _ = t.read(&mut buf);
    alive(&srv);
}

// A document written through the document API into an SQL table with an
// INTEGER primary key must not make the whole table unreadable by SQL.
#[test]
fn one_document_api_row_does_not_break_an_integer_table() {
    let (_d, e) = engine();
    e.sql("CREATE TABLE n (id INTEGER PRIMARY KEY, a TEXT)", &[])
        .unwrap();
    e.sql("INSERT INTO n (id, a) VALUES (1, 'x')", &[]).unwrap();
    let inserted = e.doc_insert("n", "abc", &j(r#"{"a":"y"}"#));
    let r = e.sql("SELECT * FROM n WHERE id = 1", &[]);
    assert!(
        r.is_ok(),
        "doc_insert returned {inserted:?}; SELECT now fails: {r:?}"
    );
}
