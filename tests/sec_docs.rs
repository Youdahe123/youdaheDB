//! Attacks on JSON documents (#127): the reserved keyspace, collection and
//! id injection, the JSON parser and merge patch, the server's memory
//! budget for document responses, version games, a malicious server
//! against the client and the CLI, and lock ordering.
//!
//! Tests named `finding_*` assert the behaviour the design promises and
//! fail on the bug they describe; the rest are attacks that held up.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use youdaheDB::client::{Client, Error, Options, Retry};
use youdaheDB::docs::DocError;
use youdaheDB::env::{std_env, EnvRef, MemEnv};
use youdaheDB::json::{self, Limits, Number, Value};
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{self, ErrorCode, Request, Response, MAX_FRAME, MAX_RESPONSE_FRAME};
use youdaheDB::{Engine, WriteBatch};

// ---- a counting allocator, to measure the server's real peak memory ----
// It counts every thread, so every test here takes `serial()`: another
// test's allocations would land in a measured window.

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            let now = LIVE.fetch_add(l.size(), SeqCst) + l.size();
            PEAK.fetch_max(now, SeqCst);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        LIVE.fetch_sub(l.size(), SeqCst);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let q = System.realloc(p, l, n);
        if !q.is_null() {
            if n >= l.size() {
                let now = LIVE.fetch_add(n - l.size(), SeqCst) + n - l.size();
                PEAK.fetch_max(now, SeqCst);
            } else {
                LIVE.fetch_sub(l.size() - n, SeqCst);
            }
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

// tests measuring memory or time run alone
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|p| p.into_inner())
}

// ---- helpers ----

fn mem_engine(seed: u64) -> Engine {
    let env: EnvRef = Arc::new(MemEnv::new(seed));
    Engine::open_with_env(&env, "db").unwrap()
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Running {
    server: Server,
    engine: Engine,
    dir: Option<PathBuf>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.server.shutdown();
        if let Some(d) = &self.dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn start_with(
    engine: Engine,
    dir: Option<PathBuf>,
    tweak: impl FnOnce(&mut ServerConfig),
) -> Running {
    let mut cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    tweak(&mut cfg);
    Running {
        server: Server::start(engine.clone(), &std_env(), cfg).unwrap(),
        engine,
        dir,
    }
}

fn start_disk(tweak: impl FnOnce(&mut ServerConfig)) -> Running {
    let dir = std::env::temp_dir().join(format!(
        "ydb-sec-docs-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = Engine::open(dir.join("db").to_str().unwrap()).unwrap();
    start_with(engine, Some(dir), tweak)
}

fn raw(addr: SocketAddr, min: u16, max: u16) -> (TcpStream, Response) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let hello = Request::Hello {
        min_version: min,
        max_version: max,
        capabilities: 0,
        mechanism: "NONE".into(),
    };
    s.write_all(&hello.encode(1)).unwrap();
    let r = read(&mut s);
    (s, r)
}

fn read(s: &mut TcpStream) -> Response {
    let f = wire::read_frame(s, MAX_RESPONSE_FRAME).unwrap();
    Response::decode(f.kind, &f.body).unwrap()
}

fn call(s: &mut TcpStream, id: u32, req: &Request) -> Response {
    s.write_all(&req.encode(id)).unwrap();
    read(s)
}

fn code(r: &Response) -> ErrorCode {
    match r {
        Response::Error { code, .. } => *code,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn obj(members: Vec<(&str, Value)>) -> Value {
    Value::Object(
        members
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn num(n: i64) -> Value {
    Value::Number(Number::from_i64(n))
}

fn parse(s: &str) -> Result<Value, json::JsonError> {
    json::parse(s, Limits::default())
}

fn no_retry() -> Options {
    Options::new()
        .retry(Retry::none())
        .io_timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
}

// =====================================================================
// Findings
// =====================================================================

/// A merge patch can grow a document past the parser's 100k-item limit:
/// the patch is acknowledged, then the document can never be read again,
/// and every scan of its collection fails.
#[test]
fn finding_patch_past_item_limit_makes_doc_unreadable() {
    let _s = serial();
    let db = mem_engine(1);
    let members: Vec<(String, Value)> = (0..100_000).map(|i| (format!("k{i}"), num(0))).collect();
    let doc = Value::Object(members);
    // exactly at the limit: parses
    assert!(parse(&doc.to_json()).is_ok());
    db.doc_insert("c", "big", &doc).unwrap();
    db.doc_insert("c", "small", &obj(vec![("a", num(1))]))
        .unwrap();
    // one more member: accepted and acknowledged
    let patched = db.doc_patch("c", "big", &obj(vec![("extra", num(1))]));
    if patched.is_ok() {
        assert!(
            db.doc_get("c", "big").is_ok(),
            "an acknowledged patch left a document that doesn't read back: {:?}",
            db.doc_get("c", "big").err()
        );
        assert!(
            db.doc_scan("c", None, 10).is_ok(),
            "one oversized document breaks every scan of its collection"
        );
    } else {
        assert!(matches!(
            patched,
            Err(DocError::TooLarge(_) | DocError::Invalid(_))
        ));
    }
}

/// The Rust API stores any `Value` under the byte limit, even one the
/// parser would refuse (deeper than 64): the insert succeeds, the reads fail.
#[test]
fn finding_insert_of_value_past_parse_limits_is_accepted_then_unreadable() {
    let _s = serial();
    let db = mem_engine(2);
    let mut v = num(1);
    for _ in 0..70 {
        v = obj(vec![("a", v)]);
    }
    match db.doc_insert("c", "deep", &v) {
        Ok(()) => assert!(
            db.doc_get("c", "deep").is_ok(),
            "insert accepted a document that can't be read back: {:?}",
            db.doc_get("c", "deep").err()
        ),
        Err(e) => assert!(matches!(e, DocError::Invalid(_)), "{e:?}"),
    }
}

/// DOC_SCAN loads and parses limit+1 (up to 1001) whole documents before it
/// cuts the page at MAX_SCAN_BYTES, while charging the budget only ~8.3 MiB:
/// 40 documents of 1 MB make the server hold ~40+ MB for a 4-row page.
/// With 4 MiB documents one request holds ~4 GB, whatever the budget.
#[test]
fn finding_doc_scan_holds_far_more_than_its_budget() {
    let _s = serial();
    let srv = start_disk(|c| c.memory_budget = 64 << 20);
    let big = "x".repeat(1_000_000);
    for i in 0..40 {
        let doc = obj(vec![("s", Value::String(big.clone()))]);
        srv.engine
            .doc_upsert("c", &format!("{i:03}"), &doc)
            .unwrap();
        srv.engine.put(&format!("k{i:03}"), &doc.to_json()).unwrap();
    }
    srv.engine.flush().unwrap();
    // a compaction still merging these tables would count toward the peak
    srv.engine.wait_for_background();
    let (mut s, _) = raw(srv.server.local_addr(), 2, 2);

    // control: a KV SCAN of the same bytes stays near its reservation
    let base = LIVE.load(SeqCst);
    PEAK.store(base, SeqCst);
    let r = call(
        &mut s,
        2,
        &Request::Scan {
            start: Some("k".into()),
            end: None,
            limit: 1000,
        },
    );
    let kv_peak = PEAK.load(SeqCst) - base;
    assert!(
        matches!(&r, Response::Rows { rows, .. } if rows.len() == 4),
        "{r:?}"
    );
    drop(r);

    let base = LIVE.load(SeqCst);
    PEAK.store(base, SeqCst);
    let r = call(
        &mut s,
        3,
        &Request::DocScan {
            coll: "c".into(),
            after: None,
            limit: 1000,
        },
    );
    let doc_peak = PEAK.load(SeqCst) - base;
    assert!(
        matches!(&r, Response::Rows { rows, .. } if rows.len() == 4),
        "{r:?}"
    );
    eprintln!(
        "peak: SCAN {} MB, DOC_SCAN {} MB",
        kv_peak >> 20,
        doc_peak >> 20
    );
    // the scan reserves 2 * MAX_RESPONSE_FRAME (~8.3 MiB) while collecting
    // a KV SCAN of the same bytes is the yardstick: same order, not 10x
    let bound = kv_peak + kv_peak / 2 + (4 << 20);
    assert!(
        doc_peak < bound,
        "DOC_SCAN held {} MB for a 4-row page; its reservation covers ~8 MB",
        doc_peak >> 20
    );
}

/// DOC_PATCH commits first and reserves its response after: out of budget,
/// the client is told BUSY (retry later) for a patch that happened.
#[test]
fn finding_patch_answered_busy_after_it_committed() {
    let _s = serial();
    let srv = start_disk(|c| c.memory_budget = 1 << 20);
    let doc = obj(vec![
        ("s", Value::String("x".repeat(600_000))),
        ("n", num(0)),
    ]);
    srv.engine.doc_insert("c", "1", &doc).unwrap();
    let (mut s, _) = raw(srv.server.local_addr(), 2, 2);
    let r = call(
        &mut s,
        2,
        &Request::DocPatch {
            coll: "c".into(),
            id: "1".into(),
            patch: r#"{"n":1}"#.into(),
        },
    );
    let now = srv.engine.doc_get("c", "1").unwrap().unwrap();
    if let Response::Error { code, .. } = &r {
        assert_eq!(*code, ErrorCode::BUSY);
        assert_eq!(
            now.get("n"),
            Some(&num(0)),
            "answered BUSY, yet the patch was applied"
        );
    }
}

/// COLLECTIONS is one unpaged ROWS response with no budget charge. About
/// 60k collections (one tiny insert each) push it past MAX_RESPONSE_FRAME,
/// and from then on every client's `collections()` fails.
#[test]
fn finding_collections_response_outgrows_a_frame() {
    let _s = serial();
    let db = mem_engine(3);
    for i in 0..61_000 {
        db.doc_insert(&format!("{i:0>64}"), "x", &obj(vec![]))
            .unwrap();
    }
    let srv = start_with(db, None, |_| {});
    let mut c = Client::connect_with(srv.server.local_addr(), no_retry()).unwrap();
    let r = c.collections();
    assert!(r.is_ok(), "collections() with 61k collections: {r:?}");
}

/// Merge patch looks every patch key up with a linear scan of the target:
/// one 60k-member patch (~1 MB, well inside the limits) costs ~1.8e9 string
/// compares while it holds a stripe lock and a server thread.
#[test]
fn finding_merge_patch_is_quadratic() {
    let _s = serial();
    let db = mem_engine(4);
    db.doc_insert("c", "1", &obj(vec![])).unwrap();
    let patch = Value::Object((0..60_000).map(|i| (format!("k{i:06}"), num(1))).collect());
    assert!(
        parse(&patch.to_json()).is_ok(),
        "the patch is within limits"
    );
    let t = Instant::now();
    db.doc_patch("c", "1", &patch).unwrap();
    let took = t.elapsed();
    assert!(
        took < Duration::from_secs(5),
        "a 60k-member patch took {took:?}"
    );
}

/// Exponents used to saturate at i128::MAX/100, so numbers past that
/// compared equal. Exponents are now bounded at 18 significant digits
/// (RFC 8259 allows limits), and everything inside compares exactly.
#[test]
fn finding_huge_exponents_compare_equal() {
    let _s = serial();
    assert!(Number::parse("1e10000000000000000000000000000000000000").is_none());
    assert!(Number::parse("1e-1000000000000000000").is_none());
    let a = Number::parse("1e999999999999999998").unwrap();
    let b = Number::parse("1e999999999999999999").unwrap();
    assert!(a < b);
    let c = Number::parse("1e-999999999999999998").unwrap();
    let d = Number::parse("1e-999999999999999999").unwrap();
    assert!(c > d);
    // leading zeros don't count
    assert!(Number::parse("1e000000000000000000000000001").is_some());
}

/// The client closes its connection after CONFLICT, NOT_FOUND or
/// INVALID_DOCUMENT, though the protocol keeps it open: every failed insert
/// costs a new connection (and a SCRAM login with users).
#[test]
fn finding_client_reconnects_after_every_document_error() {
    let _s = serial();
    let accepts = Arc::new(AtomicUsize::new(0));
    let a2 = accepts.clone();
    let addr = fake(move |s| {
        a2.fetch_add(1, SeqCst);
        serve(s, 2, |id, _| {
            Response::Error {
                code: ErrorCode::CONFLICT,
                message: "exists".into(),
            }
            .encode(id)
        });
    });
    let mut c = Client::connect_with(addr.as_str(), no_retry()).unwrap();
    for _ in 0..3 {
        let e = c.insert("c", "1", "{}").unwrap_err();
        assert_eq!(e.code(), Some(ErrorCode::CONFLICT));
    }
    assert_eq!(
        accepts.load(SeqCst),
        1,
        "connections opened for 3 conflicts"
    );
}

/// `doc list --json` and `collections --json` escape bidi and C1 controls
/// inside documents (safe_json) but not in ids or collection names
/// (json_str), so a malicious server can still reorder the terminal line.
#[test]
fn finding_cli_json_output_leaves_bidi_in_ids_raw() {
    let _s = serial();
    let addr = fake(|s| {
        serve(s, 2, |id, req| match req {
            Request::DocScan { .. } => Response::Rows {
                rows: vec![(
                    "evil\u{202e}gnp.exe\u{9b}31m".into(),
                    "{\"a\":\"\\u202e\"}".into(),
                )],
                next: None,
            }
            .encode(id),
            _ => Response::Ok.encode(id),
        })
    });
    let o = cli(&["--addr", &addr, "--no-retry", "--json", "doc", "list", "c"]);
    assert_eq!(o.0, Some(0), "{}", o.2);
    let out = o.1;
    assert!(
        !out.contains('\u{202e}'),
        "raw RLO in --json output: {out:?}"
    );
    assert!(
        !out.contains('\u{9b}'),
        "raw C1 CSI in --json output: {out:?}"
    );
}

// =====================================================================
// Attacks that held up
// =====================================================================

const RESERVED: &[&str] = &[
    "\0",
    "\0\0",
    "\0d\0users\0x",
    "\0c\0users",
    "\0\u{1}",
    "\0\u{10ffff}",
];

#[test]
fn reserved_keys_refused_by_every_public_write_and_read() {
    let _s = serial();
    let db = mem_engine(10);
    db.doc_insert("users", "x", &obj(vec![("a", num(1))]))
        .unwrap();
    for &k in RESERVED {
        assert!(db.put(k, "v").is_err(), "put {k:?}");
        assert!(db.delete(k).is_err(), "delete {k:?}");
        assert!(db.get(k).is_err(), "get {k:?}");
        assert!(
            db.put_batch(&[("ok", "1"), (k, "v")]).is_err(),
            "put_batch {k:?}"
        );
        assert!(db.delete_batch(&["ok", k]).is_err(), "delete_batch {k:?}");
        let mut b = WriteBatch::new();
        b.put("fine", "1").delete(k);
        assert!(db.write(b).is_err(), "write {k:?}");
    }
    // the refused batches were all-or-nothing
    assert_eq!(db.get("ok").unwrap(), None);
    assert_eq!(db.get("fine").unwrap(), None);
    assert!(db.doc_get("users", "x").unwrap().is_some());
    // the edges stay ordinary keys
    for k in ["", "\u{1}", "\u{1}\0"] {
        db.put(k, "v").unwrap();
        assert_eq!(db.get(k).unwrap().as_deref(), Some("v"));
    }
}

#[test]
fn public_scans_never_show_system_keys() {
    let _s = serial();
    let db = mem_engine(11);
    let user = ["", "\u{1}", "\u{1}\0", "a", "z", "\u{10ffff}"];
    for k in user {
        db.put(k, "u").unwrap();
    }
    for i in 0..30 {
        db.doc_insert(&format!("c{i}"), "id", &obj(vec![])).unwrap();
        if i == 10 {
            db.flush().unwrap();
        }
    }
    let bounds: Vec<Option<&str>> = vec![
        None,
        Some(""),
        Some("\0"),
        Some("\0\0"),
        Some("\0c"),
        Some("\0d\0c1\0"),
        Some("\0\u{10ffff}"),
        Some("\u{1}"),
        Some("\u{1}\0"),
        Some("a"),
        Some("\u{10ffff}"),
    ];
    let check = |rows: Vec<(String, String)>, what: &str| {
        for (k, _) in &rows {
            assert!(!k.starts_with('\0'), "{what}: leaked {k:?}");
        }
        rows.into_iter().map(|(k, _)| k).collect::<Vec<_>>()
    };
    let all = check(
        db.scan()
            .unwrap()
            .iter()
            .unwrap()
            .map(Result::unwrap)
            .collect(),
        "scan",
    );
    assert_eq!(all, user.to_vec());
    for s in &bounds {
        for e in &bounds {
            let rows = db
                .scan_range(*s, *e)
                .unwrap()
                .iter()
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let got = check(rows, &format!("{s:?}..{e:?}"));
            let want: Vec<String> = user
                .iter()
                .filter(|k| s.is_none_or(|s| **k >= s) && e.is_none_or(|e| **k < e))
                .map(|k| k.to_string())
                .collect();
            assert_eq!(got, want, "{s:?}..{e:?}");
        }
    }
    for p in ["\0", "\0d", "\0d\0", "\0c\0"] {
        let rows: Vec<_> = db.scan_prefix(p).unwrap().iter().unwrap().collect();
        assert!(rows.is_empty(), "prefix {p:?}");
    }
    let rows = check(
        db.scan_prefix("")
            .unwrap()
            .iter()
            .unwrap()
            .map(Result::unwrap)
            .collect(),
        "prefix \"\"",
    );
    assert_eq!(rows, user.to_vec());
}

#[test]
fn wire_kv_requests_cant_reach_system_keys() {
    let _s = serial();
    let srv = start_disk(|_| {});
    srv.engine.doc_insert("users", "x", &obj(vec![])).unwrap();
    srv.engine.put("", "empty").unwrap();
    srv.engine.put("a", "1").unwrap();
    let (mut s, _) = raw(srv.server.local_addr(), 1, 2);
    let mut id = 2;
    for &k in RESERVED {
        for req in [
            Request::Get { key: k.into() },
            Request::Put {
                key: k.into(),
                value: "v".into(),
            },
            Request::Delete { key: k.into() },
        ] {
            id += 1;
            assert_eq!(
                code(&call(&mut s, id, &req)),
                ErrorCode::BAD_REQUEST,
                "{req:?}"
            );
        }
    }
    // page one row at a time from the very start: "" then cursor "\0"
    let mut start: Option<String> = None;
    let mut keys = Vec::new();
    loop {
        id += 1;
        let r = call(
            &mut s,
            id,
            &Request::Scan {
                start: start.clone(),
                end: None,
                limit: 1,
            },
        );
        let Response::Rows { rows, next } = r else {
            panic!("{r:?}")
        };
        keys.extend(rows.into_iter().map(|(k, _)| k));
        match next {
            Some(n) => start = Some(n),
            None => break,
        }
        assert!(keys.len() < 10, "paging loops: {keys:?}");
    }
    assert_eq!(keys, vec!["".to_string(), "a".to_string()]);
    for st in ["\0", "\0d\0users\0", "\0c"] {
        id += 1;
        let r = call(
            &mut s,
            id,
            &Request::Scan {
                start: Some(st.into()),
                end: Some("\u{1}".into()),
                limit: 100,
            },
        );
        assert!(
            matches!(&r, Response::Rows { rows, .. } if rows.is_empty()),
            "{r:?}"
        );
    }
}

#[test]
fn collections_and_ids_cant_reach_each_other() {
    let _s = serial();
    let db = mem_engine(12);
    for c in ["a", "a-b", "a_", "A", "ab", "a0"] {
        db.doc_insert(c, "1", &obj(vec![("c", Value::String(c.into()))]))
            .unwrap();
    }
    db.doc_insert("a", "\u{1}", &obj(vec![])).unwrap();
    db.doc_insert("a", "\u{10ffff}", &obj(vec![])).unwrap();
    let ids = |after: Option<&str>| -> Vec<String> {
        db.doc_scan("a", after, 100)
            .unwrap()
            .into_iter()
            .map(|(i, _)| i)
            .collect()
    };
    assert_eq!(ids(None), vec!["\u{1}", "1", "\u{10ffff}"]);
    for after in [
        "\u{1}",
        "\u{1}\u{1}",
        "\u{10ffff}",
        "\u{10ffff}\u{10ffff}",
        "zzz",
    ] {
        for id in ids(Some(after)) {
            assert!(id.as_str() > after, "{after:?} -> {id:?}");
        }
    }
    // `after` with a NUL can't step into the next collection
    assert!(ids(Some("1\0")).iter().all(|i| i == "\u{10ffff}"));
    assert!(ids(Some("\u{10ffff}\0\0\0")).is_empty());
    for bad in ["", "a/b", "a\0b", "a.b", "é", &"x".repeat(65), " a"] {
        assert!(
            db.doc_insert(bad, "1", &obj(vec![])).is_err(),
            "coll {bad:?}"
        );
        assert!(db.doc_scan(bad, None, 1).is_err(), "scan {bad:?}");
    }
    for bad in ["", "a\0b", "\0", &"x".repeat(513)] {
        assert!(db.doc_insert("a", bad, &obj(vec![])).is_err(), "id {bad:?}");
        assert!(db.doc_get("a", bad).is_err(), "get id {bad:?}");
    }
    assert!(db.doc_insert("a", &"é".repeat(256), &obj(vec![])).is_ok());
    assert_eq!(
        db.collections().unwrap(),
        vec!["A", "a", "a-b", "a0", "a_", "ab"]
    );
}

#[test]
fn parser_dos_inputs_fail_fast_or_parse_linearly() {
    let _s = serial();
    let t = Instant::now();
    // deep nesting: refused at 65 without a stack overflow
    for open in ["[", "{\"a\":"] {
        let s = open.repeat(1_000_000);
        assert!(parse(&s).is_err());
    }
    assert!(parse(&format!("{}{}", "[".repeat(64), "]".repeat(64))).is_ok());
    assert!(parse(&format!("{}{}", "[".repeat(65), "]".repeat(65))).is_err());
    // the byte limit comes first
    assert!(parse(&" ".repeat(Limits::default().max_bytes + 1)).is_err());
    // 4 MB of escapes, a 4 MB mantissa and a 4 MB exponent
    let esc = format!("\"{}\"", "\\n\\u0041\\ud83d\\ude00".repeat(4_000_000 / 20));
    assert!(parse(&esc).is_ok());
    let digits = "9".repeat(4_000_000 - 10);
    let a = Number::parse(&format!("1{digits}")).unwrap();
    let b = Number::parse(&format!("1{digits}0")).unwrap();
    assert!(a < b);
    // a 4 MB exponent is refused, fast
    assert!(Number::parse(&format!("1e{digits}")).is_none());
    assert!(parse(&format!("1e-{digits}")).is_err());
    assert!(Number::parse("1e999999999").unwrap() > Number::parse("9e999999998").unwrap());
    assert_eq!(
        Number::parse("-0").unwrap(),
        Number::parse("0e999999999").unwrap()
    );
    // 100k keys, the last a duplicate of the first
    let mut s = String::from("{");
    for i in 0..99_999 {
        s.push_str(&format!("\"k{i}\":0,"));
    }
    s.push_str("\"k0\":1}");
    assert!(parse(&s).unwrap_err().message.contains("twice"));
    // too many items
    let many = format!("[{}0]", "0,".repeat(100_000));
    assert!(parse(&many).is_err());
    // truncations at every byte of a small document never panic
    let doc = r#"{"a":[1,2.5e-3,{"b":"é😀"}],"c":null,"d":true}"#;
    for i in 0..doc.len() {
        if doc.is_char_boundary(i) {
            assert!(parse(&doc[..i]).is_err());
        }
    }
    for bad in [
        r#""\ud800""#,
        r#""\udc00""#,
        r#""\ud800A""#,
        "01",
        "-",
        "1.",
        "1e",
        "\"\u{1}\"",
    ] {
        assert!(parse(bad).is_err(), "{bad:?}");
    }
    assert!(t.elapsed() < Duration::from_secs(30), "{:?}", t.elapsed());
}

#[test]
fn merge_patch_growth_past_the_limit_is_too_large_and_unchanged() {
    let _s = serial();
    let db = mem_engine(13);
    let half = "x".repeat(json::Limits::default().max_bytes / 2);
    let doc = obj(vec![("a", Value::String(half.clone()))]);
    db.doc_insert("c", "1", &doc).unwrap();
    let r = db.doc_patch("c", "1", &obj(vec![("b", Value::String(half))]));
    assert!(matches!(r, Err(DocError::TooLarge(_))), "{r:?}");
    assert_eq!(db.doc_get("c", "1").unwrap().unwrap(), doc);
    // a deep patch on a deep document stays within depth 64
    let mut p = num(1);
    for _ in 0..63 {
        p = obj(vec![("a", p)]);
    }
    db.doc_upsert("c", "2", &p).unwrap();
    db.doc_patch("c", "2", &p).unwrap();
    assert!(db.doc_get("c", "2").is_ok());
    // a non-object patch is refused
    assert!(matches!(
        db.doc_patch("c", "2", &num(1)),
        Err(DocError::Invalid(_))
    ));
}

#[test]
fn version_games_and_malformed_doc_frames() {
    let _s = serial();
    let srv = start_disk(|_| {});
    let addr = srv.server.local_addr();
    for (min, max) in [(2, 1), (3, 2), (0, 0), (u16::MAX, u16::MAX)] {
        let (_s, r) = raw(addr, min, max);
        assert_eq!(code(&r), ErrorCode::UNSUPPORTED_VERSION, "{min}..{max}");
    }
    let (_s, r) = raw(addr, 0, u16::MAX);
    assert!(matches!(r, Response::Welcome { version: 2, .. }), "{r:?}");
    // every document kind on a v1 session: BAD_REQUEST, the session lives
    let (mut s, _) = raw(addr, 1, 1);
    let reqs = [
        Request::DocInsert {
            coll: "c".into(),
            id: "1".into(),
            doc: "{}".into(),
        },
        Request::DocGet {
            coll: "c".into(),
            id: "1".into(),
        },
        Request::DocScan {
            coll: "c".into(),
            after: None,
            limit: 1,
        },
        Request::Collections {
            after: None,
            limit: 1000,
        },
    ];
    for (i, r) in reqs.iter().enumerate() {
        assert_eq!(
            code(&call(&mut s, 10 + i as u32, r)),
            ErrorCode::BAD_REQUEST
        );
    }
    assert!(srv.engine.collections().unwrap().is_empty());
    assert_eq!(call(&mut s, 20, &Request::Ping), Response::Pong);
    // v2: bad bodies
    let (mut s, _) = raw(addr, 2, 2);
    let mut frame = Request::DocGet {
        coll: "c".into(),
        id: "1".into(),
    }
    .encode(3);
    frame.push(0); // trailing byte
    let len = (frame.len() - 4) as u32;
    frame[..4].copy_from_slice(&len.to_le_bytes());
    s.write_all(&frame).unwrap();
    assert_eq!(code(&read(&mut s)), ErrorCode::BAD_REQUEST);
    let long = "x".repeat(513);
    let r = call(
        &mut s,
        4,
        &Request::DocScan {
            coll: "c".into(),
            after: Some(long.clone()),
            limit: 1,
        },
    );
    assert_eq!(code(&r), ErrorCode::TOO_LARGE);
    let r = call(
        &mut s,
        5,
        &Request::DocGet {
            coll: long,
            id: "1".into(),
        },
    );
    assert_eq!(code(&r), ErrorCode::TOO_LARGE);
    let r = call(
        &mut s,
        6,
        &Request::DocScan {
            coll: "c".into(),
            after: None,
            limit: 0,
        },
    );
    assert_eq!(code(&r), ErrorCode::BAD_REQUEST);
    for (i, doc) in ["[1]", "1", "\"s\"", "{", "{\"a\":1}x", "{\"a\":1,\"a\":2}"]
        .iter()
        .enumerate()
    {
        let r = call(
            &mut s,
            7 + i as u32,
            &Request::DocInsert {
                coll: "c".into(),
                id: "1".into(),
                doc: doc.to_string(),
            },
        );
        assert_eq!(code(&r), ErrorCode::INVALID_DOCUMENT, "{doc}");
    }
    // a reserved-looking id is just an id inside its collection
    let r = call(
        &mut s,
        30,
        &Request::DocInsert {
            coll: "c".into(),
            id: "\u{1}\0c\0x".into(),
            doc: "{}".into(),
        },
    );
    assert_eq!(code(&r), ErrorCode::INVALID_DOCUMENT);
    assert_eq!(call(&mut s, 31, &Request::Ping), Response::Pong);
}

// ---- a malicious server ----

fn fake(handler: impl Fn(TcpStream) + Send + Sync + 'static) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let h = Arc::new(handler);
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let h = h.clone();
            std::thread::spawn(move || h(s));
        }
    });
    addr
}

fn serve(mut s: TcpStream, version: u16, answer: impl Fn(u32, &Request) -> Vec<u8>) {
    let Ok(f) = wire::read_frame(&mut s, MAX_FRAME) else {
        return;
    };
    let _ = s.write_all(
        &Response::Welcome {
            version,
            capabilities: 0,
        }
        .encode(f.id),
    );
    while let Ok(f) = wire::read_frame(&mut s, MAX_FRAME) {
        let Ok(req) = Request::decode(f.kind, &f.body) else {
            return;
        };
        if s.write_all(&answer(f.id, &req)).is_err() {
            return;
        }
    }
}

fn docs_against(answer: fn(u32, &Request) -> Vec<u8>) -> Vec<Result<(String, String), Error>> {
    let addr = fake(move |s| serve(s, 2, answer));
    let mut c = Client::connect_with(addr.as_str(), no_retry()).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let d2 = done.clone();
    // a watchdog: the iterator must end by itself
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(20));
        assert!(d2.load(SeqCst), "Docs iterator still running after 20 s");
    });
    let out: Vec<_> = c.docs("c").take(10_000).collect();
    done.store(true, SeqCst);
    assert!(out.len() < 10_000, "the iterator ran away");
    out
}

fn rows(id: u32, rows: &[&str], next: Option<&str>) -> Vec<u8> {
    Response::Rows {
        rows: rows
            .iter()
            .map(|r| (r.to_string(), "{}".to_string()))
            .collect(),
        next: next.map(str::to_string),
    }
    .encode(id)
}

#[test]
fn malicious_server_cant_loop_the_docs_iterator() {
    let _s = serial();
    // the same cursor forever
    let out = docs_against(|id, _| rows(id, &["a"], Some("a")));
    assert!(
        matches!(out.last(), Some(Err(Error::Protocol(_)))),
        "{out:?}"
    );
    // ids out of order within a page
    let out = docs_against(|id, _| rows(id, &["b", "a"], None));
    assert!(
        matches!(out.last(), Some(Err(Error::Protocol(_)))),
        "{out:?}"
    );
    // a cursor that isn't the last id
    let out = docs_against(|id, _| rows(id, &["a", "b"], Some("z")));
    assert!(
        matches!(out.last(), Some(Err(Error::Protocol(_)))),
        "{out:?}"
    );
    // empty page with a cursor
    let out = docs_against(|id, _| rows(id, &[], Some("a")));
    assert!(
        matches!(out.last(), Some(Err(Error::Protocol(_)))),
        "{out:?}"
    );
    // a page that goes back before the previous cursor
    let out = docs_against(|id, r| match r {
        Request::DocScan { after: None, .. } => rows(id, &["m"], Some("m")),
        _ => rows(id, &["a"], Some("a")),
    });
    assert!(
        matches!(out.last(), Some(Err(Error::Protocol(_)))),
        "{out:?}"
    );
    // a cursor too long to send back ends with an error, not a panic
    let out = docs_against(|id, _| {
        let long = "z".repeat(600);
        rows(id, &[&long], Some(&long))
    });
    assert!(matches!(out.last(), Some(Err(_))), "{out:?}");
}

fn cli(args: &[&str]) -> (Option<i32>, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_youdahedb-cli"))
        .args(args)
        .env_remove("YOUDAHEDB_ADDR")
        .env_remove("YOUDAHEDB_PASSWORD")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let ro = std::thread::spawn(move || {
        let mut b = String::new();
        let _ = so.read_to_string(&mut b);
        b
    });
    let re = std::thread::spawn(move || {
        let mut b = String::new();
        let _ = se.read_to_string(&mut b);
        b
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s.code();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    (status, ro.join().unwrap(), re.join().unwrap())
}

#[test]
fn malicious_server_vs_cli_documents() {
    let _s = serial();
    let addr = fake(|s| {
        serve(s, 2, |id, req| match req {
            Request::DocGet { id: doc, .. } if doc == "notjson" => {
                Response::Value(Some("{\"a\":1}\n{\"b\":".into())).encode(id)
            }
            Request::DocGet { .. } => {
                Response::Value(Some("{\"a\":\"\\u001b[2J\u{202e}\u{200b}\u{9b}\"}".into()))
                    .encode(id)
            }
            Request::DocScan { .. } => Response::Rows {
                rows: vec![("x".into(), "not json".into())],
                next: None,
            }
            .encode(id),
            Request::Collections { .. } => Response::Rows {
                rows: vec![("\u{1b}]0;pwn\u{7}\u{202e}".into(), String::new())],
                next: None,
            }
            .encode(id),
            _ => Response::Ok.encode(id),
        })
    });
    let base = ["--addr", addr.as_str(), "--no-retry"];
    let run = |extra: &[&str]| {
        let mut a: Vec<&str> = base.to_vec();
        a.extend_from_slice(extra);
        cli(&a)
    };
    let (c, o, e) = run(&["doc", "get", "c", "notjson"]);
    assert_eq!(c, Some(6), "{o}{e}");
    let (c, o, e) = run(&["--json", "doc", "get", "c", "notjson"]);
    assert_eq!(c, Some(6), "{o}{e}");
    assert!(!o.contains("\"b\""), "{o}");
    let (c, o, e) = run(&["doc", "list", "c"]);
    assert_eq!(c, Some(6), "{o}{e}");
    for json in [false, true] {
        let mut a = vec![];
        if json {
            a.push("--json");
        }
        a.extend(["doc", "get", "c", "x"]);
        let (c, o, e) = run(&a);
        assert_eq!(c, Some(0), "{o}{e}");
        for bad in ['\u{1b}', '\u{202e}', '\u{200b}', '\u{9b}'] {
            assert!(!o.contains(bad), "{bad:?} raw in {o:?}");
        }
        let line = o.trim_end();
        let v = parse(line).unwrap_or_else(|e| panic!("{line:?}: {e}"));
        assert!(matches!(v, Value::Object(_)));
    }
    let (c, o, _) = run(&["collections"]);
    assert_eq!(c, Some(0));
    for bad in ['\u{1b}', '\u{7}', '\u{202e}'] {
        assert!(!o.contains(bad), "{bad:?} raw in {o:?}");
    }
}

#[test]
fn no_deadlock_between_stripes_registry_and_engine() {
    let _s = serial();
    let db = mem_engine(20);
    let stop = Arc::new(AtomicBool::new(false));
    let mut hs = Vec::new();
    for t in 0..8i64 {
        let db = db.clone();
        hs.push(std::thread::spawn(move || {
            for i in 0..300 {
                let coll = format!("c{}", i % 37);
                let id = format!("{}", (i * 7 + t) % 11);
                let _ = db.doc_insert(&coll, &id, &obj(vec![("t", num(t))]));
                let _ = db.doc_patch(&coll, &id, &obj(vec![("i", num(i))]));
                if i % 5 == 0 {
                    let _ = db.doc_delete(&coll, &id);
                }
                let _ = db.doc_upsert(&coll, &id, &obj(vec![]));
                let _ = db.doc_scan(&coll, None, 5);
                if i % 50 == t {
                    let _ = db.flush();
                }
            }
        }));
    }
    {
        let db = db.clone();
        let stop = stop.clone();
        hs.push(std::thread::spawn(move || {
            while !stop.load(SeqCst) {
                let _ = db.compact();
                let _ = db.collections();
                db.set_compaction_rate(1 << 20);
            }
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(120);
    while hs[..8].iter().any(|h| !h.is_finished()) {
        assert!(Instant::now() < deadline, "doc operations deadlocked");
        std::thread::yield_now();
    }
    stop.store(true, SeqCst);
    for h in hs {
        h.join().unwrap();
    }
    // every collection with a document is registered exactly once
    let colls = db.collections().unwrap();
    let mut sorted = colls.clone();
    sorted.dedup();
    assert_eq!(colls, sorted);
    for i in 0..37 {
        let c = format!("c{i}");
        if !db.doc_scan(&c, None, 1).unwrap().is_empty() {
            assert!(
                colls.contains(&c),
                "{c} has documents but no registry entry"
            );
        }
    }
}

/// The client's `collections()` pager accepts an empty page whose cursor
/// equals the last name it already has, and asks again with the same
/// `after`: a malicious server spins it forever.
#[test]
fn finding_malicious_server_loops_client_collections() {
    let _s = serial();
    let addr = fake(|s| {
        serve(s, 2, |id, req| match req {
            Request::Collections { after: None, .. } => Response::Rows {
                rows: vec![("a".into(), String::new())],
                next: Some("a".into()),
            }
            .encode(id),
            _ => Response::Rows {
                rows: vec![],
                next: Some("a".into()),
            }
            .encode(id),
        })
    });
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut c = Client::connect_with(addr.as_str(), no_retry()).unwrap();
        let _ = tx.send(c.collections());
    });
    let r = rx.recv_timeout(Duration::from_secs(10));
    assert!(
        matches!(r, Ok(Err(Error::Protocol(_)))),
        "collections() against a repeating cursor: {r:?} (Timeout = spinning)"
    );
}
