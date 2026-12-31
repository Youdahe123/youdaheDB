//! Attacks on secondary indexes and find (#128): find cursors, malformed
//! FIND frames, write amplification and batch limits, the backfill and its
//! races with writers, create/drop storms, the jobs thread at shutdown, and
//! a malicious server against the client's Find iterator and the CLI.
//!
//! Tests named `finding_*` assert the behaviour the design promises and
//! fail on the bug they describe; the rest are attacks that held up.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

mod common;

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use youdaheDB::client::{Client, Error, FindCond, Options, Retry};
use youdaheDB::config::Config;
use youdaheDB::docs::{Cond, DocError, IndexState};
use youdaheDB::env::{
    std_env, Env, EnvFile, EnvListener, EnvLock, EnvRef, EnvStream, EnvThread, MemEnv, ThreadBody,
};
use youdaheDB::json::{self, Limits, Value};
use youdaheDB::log::Logger;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{self, kind, ErrorCode, Request, Response, MAX_FRAME, MAX_RESPONSE_FRAME};
use youdaheDB::Engine;

// ---- helpers ----

fn mem_engine(seed: u64) -> Engine {
    let env: EnvRef = Arc::new(MemEnv::new(seed));
    Engine::open_with_env(&env, "db").unwrap()
}

fn j(s: &str) -> Value {
    json::parse(s, Limits::default()).unwrap()
}

fn state(e: &Engine, coll: &str, path: &str) -> IndexState {
    e.indexes(coll)
        .unwrap()
        .into_iter()
        .find(|d| d.path == path)
        .map(|d| d.state)
        .expect("index exists")
}

// waits (under a deadline) until no index of `coll` is building or dropping
fn settle(e: &Engine, coll: &str) {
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
        assert!(t.elapsed() < Duration::from_secs(120), "jobs never settled");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn find_all(e: &Engine, coll: &str, path: &str, cond: &Cond) -> Vec<String> {
    let mut out = Vec::new();
    let mut after = None;
    for _ in 0..100_000 {
        let p = e
            .find(coll, path, cond, after.as_deref(), 1000, 4 << 20)
            .unwrap();
        out.extend(p.rows.into_iter().map(|(id, _)| id));
        match p.next {
            Some(n) => after = Some(n),
            None => return out,
        }
    }
    panic!("find never ended");
}

fn ge(v: &str) -> Cond {
    Cond::Range {
        lower: Some((j(v), true)),
        upper: None,
    }
}

// a value spinning until `f` holds, or a panic after `secs`
fn wait_until(secs: u64, what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out: {what}");
        std::thread::yield_now();
    }
}

// =====================================================================
// Findings
// =====================================================================

/// The backfill commits up to 32 documents' entries in one batch. Each
/// entry key repeats the document id, so 32 valid documents (each with
/// the allowed 2,000 entries and a 512-byte id) make a ~35 MB batch, over
/// MAX_BATCH_BODY (16 MiB): the engine refuses it and the index fails with
/// "backfill stopped". The same documents written one at a time to a ready
/// index are accepted, so the data is valid and can never be indexed by a
/// create on existing data.
#[test]
fn finding_backfill_fails_a_valid_index_on_the_batch_limit() {
    let e = mem_engine(1);
    let values: Vec<String> = (0..2000).map(|i| i.to_string()).collect();
    let doc = j(&format!("{{\"v\":[{}]}}", values.join(",")));
    let id = |i: usize| format!("{i:03}{}", "x".repeat(509));
    // control: a ready index takes these documents one by one
    e.create_index("ok", "v").unwrap();
    settle(&e, "ok");
    for i in 0..32 {
        e.doc_insert("ok", &id(i), &doc).unwrap();
    }
    assert_eq!(state(&e, "ok", "v"), IndexState::Ready);
    assert_eq!(find_all(&e, "ok", "v", &Cond::Eq(j("1999"))).len(), 32);
    // the same documents, then the index
    for i in 0..32 {
        e.doc_insert("c", &id(i), &doc).unwrap();
    }
    e.create_index("c", "v").unwrap();
    settle(&e, "c");
    assert_eq!(
        state(&e, "c", "v"),
        IndexState::Ready,
        "valid data failed the build"
    );
}

// ---- an Env whose index jobs thread starts only when the gate opens ----

#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }
    fn wait(&self) {
        let mut g = self.open.lock().unwrap();
        while !*g {
            g = self.cv.wait(g).unwrap();
        }
    }
}

// opens the gate and lets every hold go on drop, so a failing test fails
// instead of hanging in the engine's drop
struct Release(Arc<Gate>, Arc<common::Hooks>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.open();
        self.1.sst.hold(false);
        self.1.hold(false);
    }
}

struct GateEnv {
    inner: EnvRef,
    gate: Arc<Gate>,
}

impl Env for GateEnv {
    fn open_read(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.inner.open_read(p)
    }
    fn open_rw(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.inner.open_rw(p)
    }
    fn open_append(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.inner.open_append(p)
    }
    fn create_truncate(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.inner.create_truncate(p)
    }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.inner.rename(a, b)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.inner.remove_file(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_dir(p)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.inner.create_dir_all(p)
    }
    fn exists(&self, p: &Path) -> bool {
        self.inner.exists(p)
    }
    fn is_plain_file(&self, path: &Path) -> io::Result<bool> {
        self.inner.is_plain_file(path)
    }
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.inner.real_path(path)
    }
    fn sync_dir(&self, p: &Path) -> io::Result<()> {
        self.inner.sync_dir(p)
    }
    fn lock_file(&self, p: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.inner.lock_file(p)
    }
    fn now(&self) -> Duration {
        self.inner.now()
    }

    fn logger(&self) -> &Logger {
        self.inner.logger()
    }
    fn next_u64(&self) -> u64 {
        self.inner.next_u64()
    }
    fn spawn(&self, name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
        if name == "youdahedb-index" {
            let g = self.gate.clone();
            return self.inner.spawn(
                name,
                Box::new(move || {
                    g.wait();
                    body()
                }),
            );
        }
        self.inner.spawn(name, body)
    }
    fn sleep(&self, d: Duration) {
        self.inner.sleep(d)
    }
    fn listen(&self, a: SocketAddr) -> io::Result<Box<dyn EnvListener>> {
        self.inner.listen(a)
    }
    fn connect(&self, a: SocketAddr, t: Duration) -> io::Result<Box<dyn EnvStream>> {
        self.inner.connect(a, t)
    }
    fn fill_secure_random(&self, b: &mut [u8]) -> io::Result<()> {
        self.inner.fill_secure_random(b)
    }
    fn create_private(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.inner.create_private(p)
    }
    fn is_private(&self, p: &Path) -> io::Result<bool> {
        self.inner.is_private(p)
    }
}

/// A write that fails a building index puts `failed` in its batch, then
/// sets the cache to Failed after the batch returns, unconditionally. The
/// backfill's last step writes `ready` if the cache still says Building.
/// When the backfill's final (empty) scan runs before the write commits and
/// its `ready` commits after it, disk ends Ready while the cache says
/// Failed: writers stop maintaining the index, and after a reopen it is
/// served as ready with documents missing. Here: a writer stalls for
/// memtable room (no write lock held), the backfill finishes behind it, and
/// a document written afterwards is invisible to find after the reopen.
#[test]
fn failed_index_stays_failed_across_reopen_when_racing_ready() {
    let rig = common::Rig::new(11);
    let gate = Arc::new(Gate::default());
    let _release = Release(gate.clone(), rig.hooks.clone());
    let env: EnvRef = Arc::new(GateEnv {
        inner: rig.env.clone(),
        gate: gate.clone(),
    });
    let mut cfg = Config::default();
    cfg.storage.dir = common::DIR.into();
    cfg.storage.memtable_size = 64 << 10;
    let db = Engine::open_with_config(&env, &cfg).unwrap();
    db.create_index("c", "v").unwrap();
    // no room: the first memtable's flush is held, the second is full
    rig.hooks.sst.hold(true);
    let big = "x".repeat(70 << 10);
    db.put("fill1", &big).unwrap();
    rig.hooks.sst.wait_started(1);
    db.put("fill2", &big).unwrap();
    // a document over the entry cap fails the building index; it and a
    // plain put wait for room, one leading and one queued
    let values: Vec<String> = (0..2001).map(|i| i.to_string()).collect();
    let big_doc = j(&format!("{{\"v\":[{}]}}", values.join(",")));
    let w = {
        let db = db.clone();
        std::thread::spawn(move || db.doc_insert("c", "x", &big_doc))
    };
    let f = {
        let db = db.clone();
        std::thread::spawn(move || db.put("fill3", "y"))
    };
    wait_until(30, "writers queued", || db.queued_requests() >= 1);
    // the backfill scans an empty collection and tries to mark the index
    // ready. Before the fix its `ready` queued behind the writer's
    // `failed` and won; now it waits on the definitions lock the failing
    // writer holds through its commit, then sees `failed` and stops.
    gate.open();
    std::thread::sleep(Duration::from_millis(300));
    assert!(db.queued_requests() < 2, "the backfill's ready got queued");
    rig.hooks.sst.hold(false);
    w.join().unwrap().unwrap();
    f.join().unwrap().unwrap();
    let before = state(&db, "c", "v");
    assert!(matches!(before, IndexState::Failed(_)), "{before:?}");
    // not maintained now: the cache says failed
    db.doc_insert("c", "y", &j("{\"v\":5}")).unwrap();
    drop(db);

    let mut cfg2 = Config::default();
    cfg2.storage.dir = common::DIR.into();
    let db = Engine::open_with_config(&rig.env, &cfg2).unwrap();
    let after = state(&db, "c", "v");
    let found = if after == IndexState::Ready {
        find_all(&db, "c", "v", &Cond::Eq(j("5")))
    } else {
        vec!["y".to_string()]
    };
    assert_eq!(
        (after, found),
        (before, vec!["y".to_string()]),
        "the index state changed across a reopen, and find misses y"
    );
}

/// One FIND page reads up to 4,096 entries and fetches and parses the
/// whole document for every one, even when only the first entry of a
/// multikey document can be returned. One ~4 MiB document with N array
/// values in range makes a single `find v >= 0` read and parse it N times
/// to return one row. Measured (release): N = 2,000 → 21 s for one page
/// (837x a get); this test uses N = 300 to stay quick. Two such documents
/// fill the 4,096-entry cap: ~40 s of one server worker per FIND request.
#[test]
fn finding_find_page_rereads_a_large_document_per_entry() {
    let e = mem_engine(3);
    e.create_index("c", "v").unwrap();
    settle(&e, "c");
    let values: Vec<String> = (0..300).map(|i| i.to_string()).collect();
    // ~3.9 MB in 80,000 strings: under the 100,000-item parse limit
    let pad: String = format!("\"{}\",", "p".repeat(46)).repeat(80_000);
    let text = format!("{{\"pad\":[{}0],\"v\":[{}]}}", pad, values.join(","));
    let doc = j(&text);
    e.doc_insert("c", "big", &doc).unwrap();
    let t = Instant::now();
    for _ in 0..5 {
        e.doc_get("c", "big").unwrap().unwrap();
    }
    let get = t.elapsed() / 5;
    let t = Instant::now();
    let page = e.find("c", "v", &ge("0"), None, 1000, 4 << 20).unwrap();
    let find = t.elapsed();
    assert_eq!(page.rows.len(), 1);
    eprintln!(
        "doc {} bytes: one get {get:?}, one find page returning 1 row {find:?}",
        text.len()
    );
    assert!(
        find < get * 20,
        "one find page cost {find:?} = {}x a get ({get:?}) for one row",
        find.as_nanos() / get.as_nanos().max(1)
    );
}

/// A document is returned only at its smallest matching value. If a write
/// moves that value behind the cursor between pages, the document is not
/// returned, although it matched (at 10) for the whole find. Accepted and
/// documented: pages are not a snapshot, and a document written during a
/// find may be missed. What holds: no document is returned twice, and
/// documents not written during the find are each returned once.
#[test]
fn a_document_rewritten_mid_find_may_be_missed_but_never_doubled() {
    let e = mem_engine(4);
    e.create_index("c", "v").unwrap();
    settle(&e, "c");
    e.doc_insert("c", "a", &j("{\"v\":[1]}")).unwrap();
    e.doc_insert("c", "x", &j("{\"v\":[5,10]}")).unwrap();
    let cond = ge("0");
    let p1 = e.find("c", "v", &cond, None, 1, 4 << 20).unwrap();
    assert_eq!(p1.rows.len(), 1);
    assert_eq!(p1.rows[0].0, "a");
    // x keeps 10, which matches; its smallest moves behind the cursor
    e.doc_patch("c", "x", &j("{\"v\":[0,10]}")).unwrap();
    let mut seen: Vec<String> = p1.rows.iter().map(|r| r.0.clone()).collect();
    let mut after = p1.next;
    while let Some(a) = after {
        let p = e.find("c", "v", &cond, Some(&a), 1, 4 << 20).unwrap();
        seen.extend(p.rows.into_iter().map(|r| r.0));
        after = p.next;
    }
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), seen.len(), "a document twice: {seen:?}");
    assert_eq!(seen.iter().filter(|s| *s == "a").count(), 1);
}

// =====================================================================
// Attacks that held up
// =====================================================================

#[test]
fn find_cursors_cant_escape_their_index() {
    let e = mem_engine(5);
    for c in ["a", "b"] {
        e.create_index(c, "v").unwrap();
        e.create_index(c, "w").unwrap();
    }
    for c in ["a", "b"] {
        for i in 0..20 {
            let doc = format!("{{\"v\":{i},\"w\":\"s{i}\",\"n\":null}}");
            e.doc_insert(c, &format!("{c}{i:02}"), &j(&doc)).unwrap();
        }
        settle(&e, c);
    }
    // a real cursor, to mutate
    let real = e
        .find("a", "v", &ge("0"), None, 3, 4 << 20)
        .unwrap()
        .next
        .unwrap();
    let mut cursors: Vec<String> = [
        "",
        "\0",
        "\u{1}",
        "a",
        "c",
        "d",
        "d2",
        "d3",
        "d3\u{10ffff}",
        "e",
        "f",
        "~",
        "\u{10ffff}",
        "\u{10ffff}\u{10ffff}",
        "\0i\0b\0",
        "\0d\0b\0b01",
        "\0x\0a\0",
        "\u{1}\0d\0a\0a01",
        "zzzz",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    cursors.push(format!("{real}\0\0\0i\0b\0"));
    cursors.push(format!("{real}\u{10ffff}"));
    cursors.push(real[..real.len() - 1].to_string());
    cursors.push("z".repeat(4096));
    let conds = [
        ("v", ge("0")),
        ("v", Cond::Eq(j("7"))),
        (
            "v",
            Cond::Range {
                lower: Some((j("3"), false)),
                upper: Some((j("12"), true)),
            },
        ),
        (
            "w",
            Cond::Range {
                lower: None,
                upper: Some((j("\"s5\""), false)),
            },
        ),
        ("w", Cond::Eq(j("\"s1\""))),
    ];
    for (path, cond) in &conds {
        for a in &cursors {
            let p = e.find("a", path, cond, Some(a), 1000, 4 << 20).unwrap();
            for (id, text) in &p.rows {
                assert!(id.starts_with('a') && id.len() == 3, "{a:?}: {id:?}");
                let doc = j(text);
                assert!(cond.matches(doc.get(path).unwrap()), "{a:?}: {text}");
                assert_eq!(e.doc_get("a", id).unwrap(), Some(doc));
            }
            if let Some(n) = &p.next {
                assert!(n.as_str() > a.as_str(), "cursor went back: {a:?} -> {n:?}");
            }
        }
    }
    assert!(matches!(
        e.find("a", "v", &ge("0"), Some(&"z".repeat(4097)), 10, 1 << 20),
        Err(DocError::Invalid(_))
    ));
    // bad conditions
    for cond in [
        Cond::Eq(j("[1]")),
        Cond::Eq(j("{}")),
        Cond::Range {
            lower: None,
            upper: None,
        },
        Cond::Range {
            lower: Some((j("1"), true)),
            upper: Some((j("\"1\""), true)),
        },
    ] {
        assert!(
            matches!(
                e.find("a", "v", &cond, None, 10, 1 << 20),
                Err(DocError::Invalid(_))
            ),
            "{cond:?}"
        );
    }
    // reversed and empty ranges: nothing, and done
    for (lo, hi) in [("5", "3"), ("5", "5")] {
        let p = e
            .find(
                "a",
                "v",
                &Cond::Range {
                    lower: Some((j(lo), false)),
                    upper: Some((j(hi), false)),
                },
                None,
                10,
                1 << 20,
            )
            .unwrap();
        assert!(p.rows.is_empty() && p.next.is_none(), "{lo}..{hi}: {p:?}");
    }
}

#[test]
fn find_values_at_the_limits() {
    let e = mem_engine(6);
    e.create_index("c", "v").unwrap();
    settle(&e, "c");
    let big_digits = "7".repeat(3 << 20);
    let huge = [
        format!("0.{big_digits}e999999999999999999"),
        format!("-0.{big_digits}e-999999999999999999"),
        format!("{big_digits}e999999999999999999"),
        "1e999999999999999999".to_string(),
        "-1e-999999999999999999".to_string(),
    ];
    for (i, n) in huge.iter().enumerate() {
        e.doc_insert("c", &format!("n{i}"), &j(&format!("{{\"v\":{n}}}")))
            .unwrap();
    }
    let long = "\u{10ffff}\0\u{1}".repeat(200_000);
    e.doc_insert(
        "c",
        "s",
        &Value::Object(vec![("v".into(), Value::String(long.clone()))]),
    )
    .unwrap();
    for (i, n) in huge.iter().enumerate() {
        let got = find_all(&e, "c", "v", &Cond::Eq(j(n)));
        assert_eq!(got, vec![format!("n{i}")], "{}", &n[..20]);
    }
    let got = find_all(&e, "c", "v", &Cond::Eq(Value::String(long.clone())));
    assert_eq!(got, vec!["s".to_string()]);
    // a cut prefix of the long string: same encoding, re-checked, no match
    let near = Value::String(format!("{}x", &long[..long.len() - 1]));
    assert!(find_all(&e, "c", "v", &Cond::Eq(near)).is_empty());
    assert_eq!(
        find_all(&e, "c", "v", &ge("-1e999999999999999999")).len(),
        5
    );
}

#[test]
fn write_amplification_limits_are_invalid_document_never_engine() {
    let e = mem_engine(7);
    let paths: Vec<String> = (0..16).map(|i| format!("p{i}")).collect();
    for p in &paths {
        e.create_index("c", p).unwrap();
    }
    assert!(matches!(
        e.create_index("c", "p16"),
        Err(DocError::Invalid(_))
    ));
    settle(&e, "c");
    // the largest keys: 512-byte id, 64-byte collection, strings cut at 128
    // four-byte characters; 2,000 entries over the 16 indexes
    let coll = "C".repeat(64);
    for p in &paths {
        e.create_index(&coll, p).unwrap();
    }
    settle(&e, &coll);
    let id = "\u{10ffff}".repeat(128);
    let value = |i: usize, salt: char| {
        // 128 characters: the longest encoding that isn't cut
        format!("\"{i:05}{salt}{}\"", "\u{10ffff}".repeat(122))
    };
    let doc = |salt: char, per: usize| {
        let fields: Vec<String> = paths
            .iter()
            .map(|p| {
                let vs: Vec<String> = (0..per).map(|i| value(i, salt)).collect();
                format!("\"{p}\":[{}]", vs.join(","))
            })
            .collect();
        j(&format!("{{{}}}", fields.join(",")))
    };
    // 16 × 125 = 2,000: accepted; replaced by a disjoint 2,000 (4,000 ops)
    e.doc_insert(&coll, &id, &doc('a', 125)).unwrap();
    e.doc_replace(&coll, &id, &doc('b', 125)).unwrap();
    e.doc_upsert(&coll, &id, &doc('a', 125)).unwrap();
    // 16 × 126 = 2,016: refused as the document's fault, nothing written
    for r in [
        e.doc_replace(&coll, &id, &doc('c', 126)),
        e.doc_upsert(&coll, &id, &doc('c', 126)),
        e.doc_insert(&coll, "other", &doc('c', 126)),
    ] {
        assert!(matches!(r, Err(DocError::Invalid(_))), "{r:?}");
    }
    let patch = j(&format!(
        "{{\"p0\":[{}]}}",
        (0..126)
            .map(|i| value(i, 'z'))
            .collect::<Vec<_>>()
            .join(",")
    ));
    assert!(matches!(
        e.doc_patch(&coll, &id, &patch),
        Err(DocError::Invalid(_))
    ));
    assert_eq!(e.doc_get(&coll, &id).unwrap(), Some(doc('a', 125)));
    assert_eq!(e.doc_get(&coll, "other").unwrap(), None);
    for p in &paths {
        assert_eq!(state(&e, &coll, p), IndexState::Ready);
    }
    assert!(e.doc_delete(&coll, &id).unwrap());
}

#[test]
fn a_document_failing_a_building_index_leaves_ready_ones_working() {
    let rig = common::Rig::new(8);
    {
        let e = rig.open();
        e.create_index("c", "r").unwrap();
        settle(&e, "c");
        for i in 0..300 {
            e.doc_insert(
                "c",
                &format!("d{i:04}"),
                &j(&format!("{{\"r\":{i},\"b\":{i}}}")),
            )
            .unwrap();
        }
    }
    let gate = Arc::new(Gate::default());
    let env: EnvRef = Arc::new(GateEnv {
        inner: rig.env.clone(),
        gate: gate.clone(),
    });
    let e = Engine::open_with_env(&env, common::DIR).unwrap();
    let _release = Release(gate.clone(), rig.hooks.clone());
    e.create_index("c", "b").unwrap();
    assert_eq!(state(&e, "c", "b"), IndexState::Building);
    // over the cap for b only once r's entry counts: r is ready, so b fails
    let vs: Vec<String> = (0..2000).map(|i| i.to_string()).collect();
    e.doc_insert(
        "c",
        "zz",
        &j(&format!("{{\"r\":1,\"b\":[{}]}}", vs.join(","))),
    )
    .unwrap();
    gate.open();
    settle(&e, "c");
    assert!(matches!(state(&e, "c", "b"), IndexState::Failed(_)));
    assert!(matches!(
        e.find("c", "b", &Cond::Eq(j("1")), None, 10, 1 << 20),
        Err(DocError::Invalid(_))
    ));
    assert_eq!(state(&e, "c", "r"), IndexState::Ready);
    let mut got = find_all(&e, "c", "r", &Cond::Eq(j("1")));
    got.sort();
    assert_eq!(got, vec!["d0001".to_string(), "zz".to_string()]);
    // drop and recreate after fixing the data: ready and exact
    e.doc_delete("c", "zz").unwrap();
    e.drop_index("c", "b").unwrap();
    e.create_index("c", "b").unwrap();
    settle(&e, "c");
    assert_eq!(state(&e, "c", "b"), IndexState::Ready);
    assert_eq!(find_all(&e, "c", "b", &ge("0")).len(), 300);
}

/// Create/drop/recreate storms against writers, finds, flush and
/// compaction: no deadlock, no panic, and afterwards the index answers
/// exactly what the documents hold.
#[test]
fn create_drop_storms_race_writers_finds_flush_and_compaction() {
    let e = mem_engine(9);
    let stop = Arc::new(AtomicBool::new(false));
    let ops = Arc::new(AtomicUsize::new(0));
    let mut threads = Vec::new();
    // the storm
    {
        let (e, stop, ops) = (e.clone(), stop.clone(), ops.clone());
        threads.push(std::thread::spawn(move || {
            let mut i = 0u64;
            while !stop.load(SeqCst) {
                let _ = e.create_index("c", "v");
                if !i.is_multiple_of(3) {
                    let _ = e.drop_index("c", "v");
                }
                let _ = e.create_index("c", "w");
                let _ = e.drop_index("c", "w");
                i += 1;
                ops.fetch_add(1, SeqCst);
            }
        }));
    }
    // writers over every stripe
    for t in 0..4u64 {
        let (e, stop, ops) = (e.clone(), stop.clone(), ops.clone());
        threads.push(std::thread::spawn(move || {
            let mut s = t + 1;
            while !stop.load(SeqCst) {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let id = format!("d{}", (s >> 33) % 200);
                let v = (s >> 20) % 50;
                let r = match (s >> 10) % 4 {
                    0 => e.doc_upsert(
                        "c",
                        &id,
                        &j(&format!("{{\"v\":[{v},{}],\"w\":{v}}}", v + 1)),
                    ),
                    1 => e.doc_delete("c", &id).map(|_| ()),
                    2 => e
                        .doc_patch("c", &id, &j(&format!("{{\"v\":{v}}}")))
                        .map(|_| ())
                        .or_else(|e| match e {
                            DocError::NotFound => Ok(()),
                            e => Err(e),
                        }),
                    _ => e
                        .find("c", "v", &ge("0"), None, 50, 1 << 20)
                        .map(|_| ())
                        .or_else(|e| match e {
                            DocError::NotFound | DocError::Building(_) => Ok(()),
                            e => Err(e),
                        }),
                };
                r.unwrap();
                ops.fetch_add(1, SeqCst);
            }
        }));
    }
    // the engine's own background work
    {
        let (e, stop) = (e.clone(), stop.clone());
        threads.push(std::thread::spawn(move || {
            let mut i = 0;
            while !stop.load(SeqCst) {
                e.flush().unwrap();
                if i % 4 == 0 {
                    e.compact().unwrap();
                }
                e.set_compaction_rate(if i % 2 == 0 { 0 } else { 1 << 20 });
                i += 1;
            }
            e.set_compaction_rate(0);
        }));
    }
    let t = Instant::now();
    let mut last = 0;
    while t.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(500));
        let now = ops.load(SeqCst);
        assert!(now > last, "no progress in 500 ms: deadlock?");
        last = now;
    }
    stop.store(true, SeqCst);
    for t in threads {
        t.join().unwrap();
    }
    let _ = e.create_index("c", "v");
    settle(&e, "c");
    assert_eq!(state(&e, "c", "v"), IndexState::Ready);
    // exact: every document found at each value it holds, nothing else
    let docs = e.doc_scan("c", None, usize::MAX).unwrap();
    let mut want = std::collections::BTreeMap::<String, Vec<String>>::new();
    for (id, doc) in &docs {
        let vs: Vec<Value> = match doc.get("v") {
            Some(Value::Array(a)) => a.clone(),
            Some(v) => vec![v.clone()],
            None => vec![],
        };
        for v in vs {
            want.entry(v.to_json()).or_default().push(id.clone());
        }
    }
    for v in 0..52 {
        let mut got = find_all(&e, "c", "v", &Cond::Eq(j(&v.to_string())));
        got.sort();
        let mut w = want.remove(&v.to_string()).unwrap_or_default();
        w.sort();
        w.dedup();
        assert_eq!(got, w, "v = {v}");
    }
    eprintln!("{} ops, {} docs", ops.load(SeqCst), docs.len());
}

/// Dropping the engine mid-backfill (and open/close loops) returns
/// promptly; a reopen resumes and finishes the build exactly.
#[test]
fn engine_drop_mid_backfill_never_hangs_and_resumes() {
    let mem = Arc::new(MemEnv::new(10));
    let env: EnvRef = mem.clone();
    {
        let e = Engine::open_with_env(&env, "db").unwrap();
        for i in 0..3000 {
            e.doc_insert(
                "c",
                &format!("{i:05}"),
                &j(&format!("{{\"v\":{}}}", i % 97)),
            )
            .unwrap();
        }
    }
    for round in 0..30 {
        let env = env.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let e = Engine::open_with_env(&env, "db").unwrap();
            if round == 0 {
                e.create_index("c", "v").unwrap();
            }
            // a few chunks in, or none
            for _ in 0..round % 5 {
                std::thread::yield_now();
            }
            drop(e);
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("engine drop hung in round {round}"));
    }
    let e = Engine::open_with_env(&env, "db").unwrap();
    settle(&e, "c");
    assert_eq!(state(&e, "c", "v"), IndexState::Ready);
    assert_eq!(find_all(&e, "c", "v", &ge("0")).len(), 3000);
    assert_eq!(find_all(&e, "c", "v", &Cond::Eq(j("5"))).len(), 31);
}

/// A crash at every point of a create, backfill and drop: after recovery
/// the index is never served with documents missing.
#[test]
fn crash_during_backfill_and_drop_never_serves_a_partial_index() {
    for cut in 0..40u64 {
        let mem = Arc::new(MemEnv::new(100 + cut));
        let env: EnvRef = mem.clone();
        {
            let e = Engine::open_with_env(&env, "db").unwrap();
            for i in 0..200 {
                e.doc_insert("c", &format!("{i:04}"), &j(&format!("{{\"v\":{}}}", i % 7)))
                    .unwrap();
            }
            e.create_index("c", "v").unwrap();
            for _ in 0..cut * 3 {
                std::thread::yield_now();
            }
            if cut % 2 == 1 {
                let _ = e.drop_index("c", "v");
                let _ = e.create_index("c", "v");
            }
            mem.crash();
        }
        let e = Engine::open_with_env(&env, "db").unwrap();
        settle(&e, "c");
        if let Some(d) = e.indexes("c").unwrap().into_iter().find(|d| d.path == "v") {
            if d.state == IndexState::Ready {
                for v in 0..7 {
                    let n = find_all(&e, "c", "v", &Cond::Eq(j(&v.to_string()))).len();
                    assert_eq!(
                        n,
                        (0..200).filter(|i| i % 7 == v).count(),
                        "cut {cut} v {v}"
                    );
                }
            }
        }
    }
}

// ---- the wire ----

struct Running {
    server: Server,
    _engine: Engine,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.server.shutdown();
    }
}

fn start(engine: Engine) -> Running {
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    Running {
        server: Server::start(engine.clone(), &std_env(), cfg).unwrap(),
        _engine: engine,
    }
}

fn connect(addr: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let hello = Request::Hello {
        min_version: 2,
        max_version: 2,
        capabilities: 0,
        mechanism: "NONE".into(),
    };
    s.write_all(&hello.encode(1)).unwrap();
    assert!(matches!(read(&mut s), Response::Welcome { .. }));
    s
}

fn read(s: &mut TcpStream) -> Response {
    let f = wire::read_frame(s, MAX_RESPONSE_FRAME).unwrap();
    Response::decode(f.kind, &f.body).unwrap()
}

fn code(r: &Response) -> ErrorCode {
    match r {
        Response::Error { code, .. } => *code,
        other => panic!("expected an error, got {other:?}"),
    }
}

// a frame from raw parts
fn frame(k: u8, id: u32, body: &[u8]) -> Vec<u8> {
    let mut f = Vec::new();
    f.extend(((6 + body.len()) as u32).to_le_bytes());
    f.push(k);
    f.push(0);
    f.extend(id.to_le_bytes());
    f.extend(body);
    f
}

fn wstr(b: &mut Vec<u8>, s: &[u8]) {
    b.extend((s.len() as u32).to_le_bytes());
    b.extend(s);
}

#[test]
fn malformed_find_frames_never_panic_and_the_session_lives() {
    // the decoder alone: every truncation and a pile of byte flips
    let good = Request::Find {
        coll: "c".into(),
        path: "a.b".into(),
        cond: FindCond::Range {
            lower: Some(("1".into(), true)),
            upper: Some(("9".into(), false)),
        },
        after: Some("d3x".into()),
        limit: 10,
    }
    .encode(1);
    let body = &good[10..];
    for n in 0..body.len() {
        let _ = Request::decode(kind::FIND, &body[..n]);
    }
    let mut s = 0x2545_f491_4f6c_dd1du64;
    for _ in 0..200_000 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let mut b = body.to_vec();
        let i = (s as usize) % b.len();
        b[i] = (s >> 32) as u8;
        for k in [
            kind::FIND,
            kind::CREATE_INDEX,
            kind::DROP_INDEX,
            kind::INDEXES,
        ] {
            let _ = Request::decode(k, &b);
        }
    }

    let e = mem_engine(12);
    e.create_index("c", "v").unwrap();
    settle(&e, "c");
    e.doc_insert("c", "1", &j("{\"v\":1}")).unwrap();
    let srv = start(e);
    let mut s = connect(srv.server.local_addr());
    let mut id = 10;
    let mut send = |s: &mut TcpStream, k: u8, body: Vec<u8>| {
        id += 1;
        s.write_all(&frame(k, id, &body)).unwrap();
        read(s)
    };
    let find_body = |op: &[u8], after: Option<&[u8]>, limit: u32| {
        let mut b = Vec::new();
        wstr(&mut b, b"c");
        wstr(&mut b, b"v");
        b.extend(op);
        match after {
            None => b.push(0),
            Some(a) => {
                b.push(1);
                wstr(&mut b, a);
            }
        }
        b.extend(limit.to_le_bytes());
        b
    };
    let eq = |v: &[u8]| {
        let mut b = vec![0u8];
        wstr(&mut b, v);
        b
    };
    let deep = "[".repeat(200_000);
    let long_str = format!("\"{}\"", "a".repeat((4 << 20) - 2));
    let big_num = format!("{}e999999999999999999", "9".repeat((4 << 20) - 30));
    let cases: Vec<(Vec<u8>, &[ErrorCode])> = vec![
        (find_body(&[2], None, 1), &[ErrorCode::BAD_REQUEST]),
        (find_body(&eq(b"1"), None, 0), &[ErrorCode::BAD_REQUEST]),
        (
            find_body(&[1, 1, 1, 0, 0, 0, b'1', 7, 0], None, 1),
            &[ErrorCode::BAD_REQUEST],
        ),
        (
            find_body(&[1, 0, 0, 0, 0], None, 1),
            &[ErrorCode::INVALID_DOCUMENT],
        ),
        (
            find_body(&eq(b"[1]"), None, 1),
            &[ErrorCode::INVALID_DOCUMENT],
        ),
        (
            find_body(&eq(b"{\"a\":1}"), None, 1),
            &[ErrorCode::INVALID_DOCUMENT],
        ),
        (
            find_body(&eq(b"1 2"), None, 1),
            &[ErrorCode::INVALID_DOCUMENT],
        ),
        (find_body(&eq(b"\xff"), None, 1), &[ErrorCode::BAD_REQUEST]),
        (
            find_body(&eq(deep.as_bytes()), None, 1),
            &[ErrorCode::INVALID_DOCUMENT],
        ),
        (
            find_body(&eq(b"1"), Some(&[b'z'; 4097]), 1),
            &[ErrorCode::TOO_LARGE],
        ),
        (
            find_body(&eq(b"1"), Some(b"\xff\xfe"), 1),
            &[ErrorCode::BAD_REQUEST],
        ),
        (find_body(&eq(b"1"), None, u32::MAX), &[]),
        (find_body(&eq(long_str.as_bytes()), None, 1), &[]),
        (find_body(&eq(big_num.as_bytes()), None, 1), &[]),
        // trailing garbage, a lying length
        (
            {
                let mut b = find_body(&eq(b"1"), None, 1);
                b.push(0);
                b
            },
            &[ErrorCode::BAD_REQUEST],
        ),
        (
            {
                let mut b = Vec::new();
                wstr(&mut b, b"c");
                b.extend(u32::MAX.to_le_bytes());
                b
            },
            &[ErrorCode::BAD_REQUEST],
        ),
    ];
    for (i, (body, want)) in cases.into_iter().enumerate() {
        let r = send(&mut s, kind::FIND, body);
        if want.is_empty() {
            assert!(matches!(r, Response::Rows { .. }), "case {i}: {r:?}");
        } else {
            assert!(want.contains(&code(&r)), "case {i}: {r:?}");
        }
        assert_eq!(send(&mut s, kind::PING, vec![]), Response::Pong, "case {i}");
    }
    // index paths over the limits
    for p in ["", ".", "a..b", "a.", "a b", "é", "a.b.c.d.e.f.g.h.i"] {
        let mut b = Vec::new();
        wstr(&mut b, b"c");
        wstr(&mut b, p.as_bytes());
        let r = send(&mut s, kind::CREATE_INDEX, b);
        assert_eq!(code(&r), ErrorCode::INVALID_DOCUMENT, "{p:?}");
    }
    let mut b = Vec::new();
    wstr(&mut b, b"c");
    wstr(&mut b, &[b'a'; 1025]);
    assert_eq!(
        code(&send(&mut s, kind::CREATE_INDEX, b)),
        ErrorCode::TOO_LARGE
    );
    let r = send(&mut s, kind::FIND, find_body(&eq(b"1"), None, 5));
    assert!(
        matches!(&r, Response::Rows { rows, .. } if rows.len() == 1),
        "{r:?}"
    );
    let _ = MAX_FRAME;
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

fn serve(mut s: TcpStream, answer: impl Fn(u32, &Request) -> Vec<u8>) {
    let Ok(f) = wire::read_frame(&mut s, MAX_FRAME) else {
        return;
    };
    let _ = s.write_all(
        &Response::Welcome {
            version: 2,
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

fn no_retry() -> Options {
    Options::new()
        .retry(Retry::none())
        .io_timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
}

fn rows(id: u32, rows: &[&str], next: Option<String>) -> Vec<u8> {
    Response::Rows {
        rows: rows
            .iter()
            .map(|r| (r.to_string(), "{}".to_string()))
            .collect(),
        next,
    }
    .encode(id)
}

fn after_of(r: &Request) -> Option<String> {
    match r {
        Request::Find { after, .. } => after.clone(),
        _ => None,
    }
}

type FoundRow = Result<(String, String), Error>;

fn find_against(answer: fn(u32, &Request) -> Vec<u8>, cap: usize) -> (Vec<FoundRow>, Duration) {
    let addr = fake(move |s| serve(s, answer));
    let mut c = Client::connect_with(addr.as_str(), no_retry()).unwrap();
    let t = Instant::now();
    let out: Vec<_> = c
        .find("c", "v", FindCond::Eq("1".into()))
        .take(cap)
        .collect();
    (out, t.elapsed())
}

#[test]
fn malicious_server_cant_loop_the_find_iterator() {
    // the same cursor forever
    let (out, _) = find_against(|id, _| rows(id, &["a"], Some("d3".into())), 100);
    assert!(
        matches!(out.last(), Some(Err(Error::Protocol(_)))),
        "{out:?}"
    );
    // a cursor going back
    let (out, _) = find_against(
        |id, r| match after_of(r) {
            None => rows(id, &["a"], Some("m".into())),
            Some(_) => rows(id, &["b"], Some("a".into())),
        },
        100,
    );
    assert!(
        matches!(out.last(), Some(Err(Error::Protocol(_)))),
        "{out:?}"
    );
    // empty pages with an advancing cursor: ends by itself, quickly
    let (out, t) = find_against(
        |id, r| {
            let next = format!("{}a", after_of(r).unwrap_or_default());
            let next = if next.len() > 3000 {
                "b".repeat(next.len() % 3000 + 1) + &next[..1]
            } else {
                next
            };
            rows(id, &[], Some(next))
        },
        100,
    );
    assert!(matches!(out.last(), Some(Err(_))), "{out:?}");
    assert!(t < Duration::from_secs(60), "{t:?}");
    // an empty page that's done
    let (out, _) = find_against(|id, _| rows(id, &[], None), 100);
    assert!(out.is_empty(), "{out:?}");
    // a wrong response kind, and an error mid-stream
    let (out, _) = find_against(|id, _| Response::Ok.encode(id), 100);
    assert!(matches!(out.last(), Some(Err(_))), "{out:?}");
    assert_eq!(out.len(), 1);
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
    let deadline = Instant::now() + Duration::from_secs(30);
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
fn malicious_server_vs_cli_index_commands() {
    let addr = fake(|s| {
        serve(s, |id, req| {
            match req {
            Request::Indexes { coll } if coll == "notjson" => Response::Rows {
                rows: vec![("v".into(), "{\"state\":".into())],
                next: None,
            }
            .encode(id),
            Request::Indexes { coll } if coll == "weird" => Response::Rows {
                rows: vec![
                    ("v".into(), "[1,2]".into()),
                    ("w".into(), "{\"state\":5,\"reason\":{\"x\":1}}".into()),
                ],
                next: None,
            }
            .encode(id),
            Request::Indexes { .. } => Response::Rows {
                rows: vec![(
                    "p\u{1b}[2J\u{202e}".into(),
                    "{\"state\":\"failed\\u001b]0;pwn\\u0007\",\"reason\":\"\\u001b[31mred\\u009b\u{200b}\\n\\r\"}"
                        .into(),
                )],
                next: None,
            }
            .encode(id),
            Request::Find { after: None, .. } => Response::Rows {
                rows: vec![("i\u{1b}[2J".into(), "{\"a\":\"\\u001b]0;x\\u0007\"}".into())],
                next: Some("d3".into()),
            }
            .encode(id),
            Request::Find { .. } => Response::Rows {
                rows: vec![("bad".into(), "nope".into())],
                next: None,
            }
            .encode(id),
            _ => Response::Ok.encode(id),
        }
        })
    });
    let base = ["--addr", addr.as_str(), "--no-retry"];
    let run = |extra: &[&str]| {
        let mut a: Vec<&str> = base.to_vec();
        a.extend_from_slice(extra);
        cli(&a)
    };
    let raw_bad = ['\u{1b}', '\u{7}', '\u{202e}', '\u{200b}', '\u{9b}', '\r'];
    for json in [false, true] {
        let mut a = vec![];
        if json {
            a.push("--json");
        }
        let mut list = a.clone();
        list.extend(["index", "list", "c"]);
        let (c, o, e) = run(&list);
        assert_eq!(c, Some(0), "{o}{e}");
        for bad in raw_bad {
            assert!(!o.contains(bad), "{bad:?} raw in {o:?}");
        }
        let mut find = a.clone();
        find.extend(["doc", "find", "c", "v", "=", "1"]);
        let (c, o, e) = run(&find);
        // the second page isn't JSON: protocol, after the first row
        assert_eq!(c, Some(6), "{o}{e}");
        for bad in raw_bad {
            assert!(!o.contains(bad), "{bad:?} raw in {o:?}");
        }
        let mut nj = a.clone();
        nj.extend(["index", "list", "notjson"]);
        let (c, o, e) = run(&nj);
        assert_eq!(c, Some(6), "{o}{e}");
        let mut w = a.clone();
        w.extend(["index", "list", "weird"]);
        let (c, o, e) = run(&w);
        assert!(c.is_some(), "hung: {o}{e}");
        assert!(!e.contains("panicked"), "{e}");
    }
}
