//! QA for JSON documents (#127): crashes at every write across flush and
//! compaction, races, scan paging near the separators, reopen, JSON edge
//! cases over the wire, merge-patch semantics, and the reserved keyspace
//! staying invisible to the key-value API.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use youdaheDB::client::{Client, Error};
use youdaheDB::docs::DocError;
use youdaheDB::env::{
    std_env, Env, EnvFile, EnvListener, EnvLock, EnvRef, EnvStream, EnvThread, MemEnv, ThreadBody,
};
use youdaheDB::json::{self, Limits, Value};
use youdaheDB::log::Logger;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{self, ErrorCode, Request, Response, MAX_RESPONSE_FRAME};
use youdaheDB::{Engine, WriteBatch};

// ---------------------------------------------------------------- helpers

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ydb-qa-docs-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&d);
    d
}

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn j(s: &str) -> Value {
    json::parse(s, Limits::default()).unwrap()
}

fn mem(seed: u64) -> (Arc<MemEnv>, Engine) {
    let m = Arc::new(MemEnv::new(seed));
    let env: EnvRef = m.clone();
    let e = Engine::open_with_env(&env, "db").unwrap();
    (m, e)
}

struct Running {
    server: Server,
    _dir: Dir,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.server.shutdown();
    }
}

fn start() -> Running {
    let dir = tmp("srv");
    let engine = Engine::open(dir.join("db").to_str().unwrap()).unwrap();
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    Running {
        server: Server::start(engine, &std_env(), cfg).unwrap(),
        _dir: Dir(dir),
    }
}

fn raw(addr: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let hello = Request::Hello {
        min_version: 1,
        max_version: 2,
        capabilities: 0,
        mechanism: "NONE".into(),
    };
    s.write_all(&hello.encode(1)).unwrap();
    let r = read(&mut s);
    assert!(matches!(r, Response::Welcome { version: 2, .. }), "{r:?}");
    s
}

fn read(s: &mut TcpStream) -> Response {
    let f = wire::read_frame(s, MAX_RESPONSE_FRAME).unwrap();
    Response::decode(f.kind, &f.body).unwrap()
}

fn call(s: &mut TcpStream, req: &Request) -> Response {
    s.write_all(&req.encode(7)).unwrap();
    read(s)
}

fn code(r: &Response) -> ErrorCode {
    match r {
        Response::Error { code, .. } => *code,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn insert(coll: &str, id: &str, doc: &str) -> Request {
    Request::DocInsert {
        coll: coll.into(),
        id: id.into(),
        doc: doc.into(),
    }
}
fn get(coll: &str, id: &str) -> Request {
    Request::DocGet {
        coll: coll.into(),
        id: id.into(),
    }
}
fn patch(coll: &str, id: &str, p: &str) -> Request {
    Request::DocPatch {
        coll: coll.into(),
        id: id.into(),
        patch: p.into(),
    }
}

// ------------------------------------------------------------ dying env
// A copy of src/env/dying.rs (it's pub(crate)): pulls the plug right
// before the budget-th mutating operation.

struct Dying {
    mem: Arc<MemEnv>,
    budget: Mutex<u64>,
    dead: AtomicBool,
    ticks: AtomicU64,
}

fn dead() -> io::Error {
    io::Error::other("qa: dead")
}

impl Dying {
    fn check(&self) -> io::Result<()> {
        if self.dead.load(Ordering::SeqCst) {
            Err(dead())
        } else {
            Ok(())
        }
    }
    fn tick(&self) -> io::Result<()> {
        self.check()?;
        let mut b = self.budget.lock().unwrap_or_else(|p| p.into_inner());
        if *b == 0 {
            self.dead.store(true, Ordering::SeqCst);
            self.mem.crash();
            return Err(dead());
        }
        *b -= 1;
        self.ticks.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct DFile(Box<dyn EnvFile>, Arc<Dying>);
impl Read for DFile {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.1.check()?;
        self.0.read(b)
    }
}
impl Write for DFile {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.1.tick()?;
        self.0.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.1.check()?;
        self.0.flush()
    }
}
impl Seek for DFile {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        self.1.check()?;
        self.0.seek(p)
    }
}
impl EnvFile for DFile {
    fn sync_all(&self) -> io::Result<()> {
        self.1.tick()?;
        self.0.sync_all()
    }
    fn set_len(&self, l: u64) -> io::Result<()> {
        self.1.tick()?;
        self.0.set_len(l)
    }
    fn len(&self) -> io::Result<u64> {
        self.1.check()?;
        self.0.len()
    }
}

struct DEnv(Arc<Dying>);
impl DEnv {
    fn wrap(&self, f: Box<dyn EnvFile>) -> Box<dyn EnvFile> {
        Box::new(DFile(f, self.0.clone()))
    }
}
impl Env for DEnv {
    fn open_read(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.check()?;
        Ok(self.wrap(self.0.mem.open_read(p)?))
    }
    fn open_rw(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.check()?;
        Ok(self.wrap(self.0.mem.open_rw(p)?))
    }
    fn open_append(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.tick()?;
        Ok(self.wrap(self.0.mem.open_append(p)?))
    }
    fn create_truncate(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.tick()?;
        Ok(self.wrap(self.0.mem.create_truncate(p)?))
    }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.0.tick()?;
        self.0.mem.rename(a, b)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.0.tick()?;
        self.0.mem.remove_file(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<Vec<PathBuf>> {
        self.0.check()?;
        self.0.mem.read_dir(p)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.0.tick()?;
        self.0.mem.create_dir_all(p)
    }
    fn exists(&self, p: &Path) -> bool {
        self.0.mem.exists(p)
    }
    fn is_plain_file(&self, path: &Path) -> io::Result<bool> {
        self.0.mem.is_plain_file(path)
    }
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.0.mem.real_path(path)
    }
    fn sync_dir(&self, p: &Path) -> io::Result<()> {
        self.0.tick()?;
        self.0.mem.sync_dir(p)
    }
    fn lock_file(&self, p: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.0.tick()?;
        self.0.mem.lock_file(p)
    }
    fn now(&self) -> Duration {
        self.0.mem.now()
    }

    fn logger(&self) -> &Logger {
        self.0.mem.logger()
    }
    fn next_u64(&self) -> u64 {
        self.0.mem.next_u64()
    }
    fn spawn(&self, n: &str, b: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
        self.0.mem.spawn(n, b)
    }
    fn sleep(&self, d: Duration) {
        self.0.mem.sleep(d)
    }
    fn listen(&self, a: SocketAddr) -> io::Result<Box<dyn EnvListener>> {
        self.0.mem.listen(a)
    }
    fn connect(&self, a: SocketAddr, t: Duration) -> io::Result<Box<dyn EnvStream>> {
        self.0.mem.connect(a, t)
    }
    fn fill_secure_random(&self, b: &mut [u8]) -> io::Result<()> {
        self.0.mem.fill_secure_random(b)
    }
    fn create_private(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.mem.create_private(p)
    }
    fn is_private(&self, p: &Path) -> io::Result<bool> {
        self.0.mem.is_private(p)
    }
}

// ------------------------------------------- crash at every write, mixed

#[derive(Clone)]
enum Op {
    Ins(&'static str, &'static str, &'static str),
    Rep(&'static str, &'static str, &'static str),
    Up(&'static str, &'static str, &'static str),
    Pat(&'static str, &'static str, &'static str),
    Del(&'static str, &'static str),
    Put(&'static str, &'static str),
    KDel(&'static str),
    Batch(&'static [(&'static str, &'static str)]),
    Flush,
    Compact,
}

fn run(e: &Engine, op: &Op) -> Result<(), String> {
    let s = |r: Result<(), DocError>| r.map_err(|e| e.to_string());
    match op {
        Op::Ins(c, i, d) => s(e.doc_insert(c, i, &j(d))),
        Op::Rep(c, i, d) => s(e.doc_replace(c, i, &j(d))),
        Op::Up(c, i, d) => s(e.doc_upsert(c, i, &j(d))),
        Op::Pat(c, i, d) => s(e.doc_patch(c, i, &j(d)).map(|_| ())),
        Op::Del(c, i) => s(e.doc_delete(c, i).map(|_| ())),
        Op::Put(k, v) => e.put(k, v).map_err(|e| e.to_string()),
        Op::KDel(k) => e.delete(k).map_err(|e| e.to_string()),
        Op::Batch(kv) => {
            let mut b = WriteBatch::new();
            for (k, v) in kv.iter() {
                b.put(k, v);
            }
            e.write(b).map_err(|e| e.to_string())
        }
        Op::Flush => e.flush().map_err(|e| e.to_string()),
        Op::Compact => e.compact().map_err(|e| e.to_string()),
    }
}

type State = (Vec<(String, Vec<(String, String)>)>, Vec<(String, String)>);

fn state(e: &Engine) -> State {
    let docs = e
        .collections()
        .unwrap()
        .into_iter()
        .map(|c| {
            let d = e
                .doc_scan(&c, None, 10_000)
                .unwrap()
                .into_iter()
                .map(|(id, v)| (id, v.to_json()))
                .collect();
            (c, d)
        })
        .collect();
    let kv = e
        .scan()
        .unwrap()
        .iter()
        .unwrap()
        .collect::<io::Result<Vec<_>>>()
        .unwrap();
    (docs, kv)
}

#[test]
fn qa_crash_at_every_write_mixed_docs_and_kv_across_flush_and_compaction() {
    let ops = [
        Op::Put("", "empty"),
        Op::Put("a", "1"),
        Op::Ins("a", "x", r#"{"n":1}"#),
        Op::Ins("a-", "x", r#"{"n":2}"#),
        Op::Put("\u{1}", "low"),
        Op::Flush,
        Op::Pat("a", "x", r#"{"n":null,"m":[1,{"z":-0}]}"#),
        Op::Batch(&[("b", "2"), ("c", "3")]),
        Op::Ins("a", "x\u{1}", r#"{}"#),
        Op::Up("b", "1", r#"{"k":1e400}"#),
        Op::Flush,
        Op::Del("a-", "x"),
        Op::KDel("a"),
        Op::Compact,
        Op::Rep("a", "x", r#"{"r":true}"#),
        Op::Ins("c", "1", r#"{"s":"😀"}"#),
        Op::Flush,
        Op::Compact,
        Op::Del("a", "x\u{1}"),
        Op::Put("zz", "end"),
    ];
    let mut states = Vec::new();
    {
        let (_m, e) = mem(11);
        states.push(state(&e));
        for op in &ops {
            run(&e, op).unwrap();
            states.push(state(&e));
        }
    }
    for budget in 0..5000u64 {
        let m = Arc::new(MemEnv::new(11));
        let dying = Arc::new(Dying {
            mem: m.clone(),
            budget: Mutex::new(budget),
            dead: AtomicBool::new(false),
            ticks: AtomicU64::new(0),
        });
        let env: EnvRef = Arc::new(DEnv(dying.clone()));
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
        if !finished && !dying.dead.load(Ordering::SeqCst) {
            panic!("budget {budget}: op {done} failed without a crash");
        }
        let menv: EnvRef = m.clone();
        let e = Engine::open_with_env(&menv, "db")
            .unwrap_or_else(|err| panic!("budget {budget}: reopen failed: {err}"));
        let got = state(&e);
        let ok = got == states[done] || (!finished && got == states[done + 1]);
        assert!(
            ok,
            "budget {budget}, {done} acked\n got {got:?}\nwant {:?}",
            states[done]
        );
        if finished {
            return;
        }
    }
    panic!("the workload never finished: raise the budget");
}

// ---------------------------------------------------------------- races

#[test]
fn qa_racing_insert_and_delete_of_one_id_keeps_count_consistent() {
    let (_m, e) = mem(1);
    let ins_ok = AtomicUsize::new(0);
    let del_ok = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for t in 0..8 {
            let (e, ins_ok, del_ok) = (&e, &ins_ok, &del_ok);
            s.spawn(move || {
                for i in 0..300 {
                    if (t + i) % 2 == 0 {
                        match e.doc_insert("r", "same", &j(r#"{"v":1}"#)) {
                            Ok(()) => {
                                ins_ok.fetch_add(1, Ordering::SeqCst);
                            }
                            Err(DocError::Conflict) => {}
                            Err(err) => panic!("{err}"),
                        }
                    } else if e.doc_delete("r", "same").unwrap() {
                        del_ok.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    let (i, d) = (ins_ok.load(Ordering::SeqCst), del_ok.load(Ordering::SeqCst));
    assert!(i == d || i == d + 1, "inserts {i}, deletes {d}");
    assert_eq!(e.doc_get("r", "same").unwrap().is_some(), i == d + 1);
    assert_eq!(e.collections().unwrap(), vec!["r".to_string()]);
}

#[test]
fn qa_concurrent_patches_of_disjoint_fields_lose_no_updates() {
    let (_m, e) = mem(2);
    for id in ["one", "two"] {
        e.doc_insert("p", id, &j("{}")).unwrap();
    }
    std::thread::scope(|s| {
        for t in 0..12 {
            let e = &e;
            s.spawn(move || {
                let id = if t % 2 == 0 { "one" } else { "two" };
                for n in 0..150 {
                    let p = format!(r#"{{"t{t}":{n}}}"#);
                    e.doc_patch("p", id, &j(&p)).unwrap();
                }
            });
        }
        // and a reader that must never see a torn or unparsable doc
        let e = &e;
        s.spawn(move || {
            for _ in 0..500 {
                for id in ["one", "two"] {
                    assert!(matches!(
                        e.doc_get("p", id).unwrap(),
                        Some(Value::Object(_))
                    ));
                }
            }
        });
    });
    for (id, parity) in [("one", 0), ("two", 1)] {
        let v = e.doc_get("p", id).unwrap().unwrap();
        let Value::Object(m) = v else { panic!() };
        let want = (0..12).filter(|t| t % 2 == parity).count();
        assert_eq!(m.len(), want, "{id}: {m:?}");
        for (k, v) in m {
            assert_eq!(v.to_json(), "149", "{id}.{k}");
        }
    }
}

#[test]
fn qa_racing_first_inserts_across_many_collections_and_ids() {
    let (_m, e) = mem(3);
    let wins = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..8 {
            let (e, wins) = (&e, &wins);
            s.spawn(move || {
                for c in 0..40 {
                    for id in 0..5 {
                        match e.doc_insert(&format!("c{c}"), &id.to_string(), &j("{}")) {
                            Ok(()) => {
                                wins.fetch_add(1, Ordering::SeqCst);
                            }
                            Err(DocError::Conflict) => {}
                            Err(err) => panic!("{err}"),
                        }
                    }
                }
            });
        }
    });
    assert_eq!(wins.load(Ordering::SeqCst), 200);
    let mut want: Vec<String> = (0..40).map(|c| format!("c{c}")).collect();
    want.sort();
    assert_eq!(e.collections().unwrap(), want);
}

// --------------------------------------------- scan paging, separators

fn tricky_ids() -> Vec<String> {
    let mut ids: Vec<String> = [
        "\u{1}",
        "\u{1}\u{1}",
        "a",
        "a\u{1}",
        "a\u{1}b",
        "a\u{2}",
        "a ",
        "a-",
        "a\u{7f}",
        "aa",
        "b",
        "\u{ffff}",
        "\u{10ffff}",
        "/",
        "../a",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    ids.push("a".repeat(512));
    ids.push(format!("{}\u{1}", "a".repeat(511)));
    ids.push("\u{10ffff}".repeat(128)); // 512 bytes
    ids.sort();
    ids
}

#[test]
fn qa_doc_scan_pages_ids_near_separators_without_leaking_collections() {
    let (_m, e) = mem(4);
    let colls = ["a", "a-", "a_", "A", "a0", "aa"];
    for c in colls {
        for id in tricky_ids() {
            e.doc_insert(c, &id, &j(&format!(r#"{{"c":"{c}"}}"#)))
                .unwrap();
        }
    }
    e.put("a", "kv").unwrap();
    for (round, c) in colls.iter().enumerate() {
        if round == 2 {
            e.flush().unwrap();
        }
        if round == 4 {
            e.compact().unwrap();
        }
        for limit in [1usize, 2, 3, 7, 1000] {
            let mut got = Vec::new();
            let mut after: Option<String> = None;
            loop {
                let page = e.doc_scan(c, after.as_deref(), limit).unwrap();
                assert!(page.len() <= limit);
                for (_, v) in &page {
                    assert_eq!(v.to_json(), format!(r#"{{"c":"{c}"}}"#));
                }
                let Some((last, _)) = page.last() else { break };
                after = Some(last.clone());
                got.extend(page.into_iter().map(|(id, _)| id));
            }
            assert_eq!(got, tricky_ids(), "coll {c} limit {limit}");
        }
    }
    let mut want: Vec<String> = colls.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(e.collections().unwrap(), want);
    // over 512 bytes and NUL are refused
    assert!(matches!(
        e.doc_insert("a", &"a".repeat(513), &j("{}")),
        Err(DocError::Invalid(_))
    ));
    assert!(matches!(
        e.doc_insert("a", "x\0y", &j("{}")),
        Err(DocError::Invalid(_))
    ));
}

#[test]
fn qa_doc_scan_over_the_wire_pages_tricky_ids() {
    let srv = start();
    let addr = srv.server.local_addr();
    let mut c = Client::connect(addr).unwrap();
    assert_eq!(c.protocol_version(), 4);
    for coll in ["a", "a-"] {
        for id in tricky_ids() {
            c.insert(coll, &id, r#"{"x":1}"#).unwrap();
        }
    }
    for limit in [1u32, 2, 5] {
        let mut got = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let p = c.doc_page("a", after.as_deref(), limit).unwrap();
            assert!(p.rows.len() <= limit as usize);
            got.extend(p.rows.iter().map(|(id, _)| id.clone()));
            match p.next {
                Some(n) => after = Some(n),
                None => break,
            }
        }
        assert_eq!(got, tricky_ids(), "limit {limit}");
    }
    let all: Vec<String> = c.docs("a-").map(|r| r.unwrap().0).collect();
    assert_eq!(all, tricky_ids());
    // raw: an after id with NUL or empty must not escape the collection
    let mut s = raw(addr);
    for after in ["", "\0", "\0\u{1}", "a\0", "\u{10ffff}\u{10ffff}\u{10ffff}"] {
        let r = call(
            &mut s,
            &Request::DocScan {
                coll: "a".into(),
                after: Some(after.into()),
                limit: 1000,
            },
        );
        if let Response::Rows { rows, .. } = &r {
            for (id, _) in rows {
                assert!(tricky_ids().contains(id), "after {after:?} leaked {id:?}");
            }
        } else {
            // refusing a malformed cursor is fine too
            assert!(matches!(r, Response::Error { .. }), "{r:?}");
        }
    }
    // limit 0 must not claim the collection is empty-and-done
    let r = call(
        &mut s,
        &Request::DocScan {
            coll: "a".into(),
            after: None,
            limit: 0,
        },
    );
    match r {
        Response::Rows { rows, next } => assert!(
            !rows.is_empty() || next.is_some(),
            "limit 0 answered an empty final page for a non-empty collection"
        ),
        Response::Error { .. } => {}
        r => panic!("{r:?}"),
    }
}

// ---------------------------------------------------- reopen, durability

#[test]
fn qa_documents_and_collections_survive_flush_compaction_and_reopen() {
    let dir = Dir(tmp("reopen"));
    let path = dir.0.join("db");
    let p = path.to_str().unwrap();
    let mut model: BTreeMap<(String, String), String> = BTreeMap::new();
    {
        let e = Engine::open(p).unwrap();
        for round in 0..4 {
            for i in 0..300 {
                let c = format!("c{}", i % 7);
                let id = format!("{i:04}\u{1}{round}");
                let d = format!(r#"{{"i":{i},"r":{round},"pad":"{}"}}"#, "p".repeat(200));
                e.doc_upsert(&c, &id, &j(&d)).unwrap();
                model.insert((c, id), j(&d).to_json());
                e.put(&format!("k{i}"), &round.to_string()).unwrap();
            }
            // delete a third of the previous round's documents
            for i in (0..300).step_by(3) {
                if round > 0 {
                    let c = format!("c{}", i % 7);
                    let id = format!("{i:04}\u{1}{}", round - 1);
                    assert!(e.doc_delete(&c, &id).unwrap());
                    model.remove(&(c, id));
                }
            }
            e.flush().unwrap();
            if round % 2 == 1 {
                e.compact().unwrap();
            }
        }
        // c7 only ever had a deleted doc: it stays registered
        e.doc_insert("c7", "gone", &j("{}")).unwrap();
        e.doc_delete("c7", "gone").unwrap();
    }
    for pass in 0..2 {
        let e = Engine::open(p).unwrap();
        let mut want: Vec<String> = (0..8).map(|c| format!("c{c}")).collect();
        want.sort();
        assert_eq!(e.collections().unwrap(), want, "pass {pass}");
        let mut got = BTreeMap::new();
        for c in e.collections().unwrap() {
            for (id, v) in e.doc_scan(&c, None, 100_000).unwrap() {
                got.insert((c.clone(), id), v.to_json());
            }
        }
        assert_eq!(got.len(), model.len(), "pass {pass}");
        assert!(got == model, "pass {pass}: documents differ after reopen");
        // the KV scan sees only the 300 KV keys
        let kv: Vec<_> = e
            .scan()
            .unwrap()
            .iter()
            .unwrap()
            .collect::<io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(kv.len(), 300);
        assert!(kv.iter().all(|(k, v)| k.starts_with('k') && v == "3"));
        if pass == 0 {
            e.compact().unwrap();
        }
    }
}

// ---------------------------------------------- JSON edge cases on wire

fn nest(depth: usize) -> String {
    // depth counts objects: {"a":{"a":...{}}}
    let mut s = String::new();
    for _ in 0..depth - 1 {
        s.push_str(r#"{"a":"#);
    }
    s.push_str("{}");
    for _ in 0..depth - 1 {
        s.push('}');
    }
    s
}

#[test]
fn qa_json_edge_cases_through_the_server() {
    let srv = start();
    let mut s = raw(srv.server.local_addr());
    let mut n = 0;
    let mut id = || {
        n += 1;
        n.to_string()
    };
    // accepted, and what's stored
    let good: &[(&str, &str)] = &[
        (&nest(64), &nest(64)),
        (
            r#"{"n":123456789012345678901234567890}"#,
            r#"{"n":123456789012345678901234567890}"#,
        ),
        (r#"{"n":-0}"#, r#"{"n":-0}"#),
        (r#"{"n":-0.0e-0}"#, r#"{"n":-0.0e-0}"#),
        (r#"{"n":1e400}"#, r#"{"n":1e400}"#),
        (r#"{"n":1E+2}"#, r#"{"n":1E+2}"#),
        (r#"{"s":"😀"}"#, "{\"s\":\"\u{1f600}\"}"),
        (r#"{"s":"\u0000"}"#, r#"{"s":"\u0000"}"#),
        (r#"{"s":"\/"}"#, r#"{"s":"/"}"#),
        (" \t\r\n{ } \n", "{}"),
        (r#"{"":1}"#, r#"{"":1}"#),
        (r#"{"a":1,"A":2}"#, r#"{"a":1,"A":2}"#),
    ];
    for (input, stored) in good {
        let i = id();
        let r = call(&mut s, &insert("j", &i, input));
        assert_eq!(r, Response::Ok, "{input}");
        assert_eq!(
            call(&mut s, &get("j", &i)),
            Response::Value(Some(stored.to_string())),
            "{input}"
        );
    }
    let bad: &[&str] = &[
        &nest(65),
        r#"{"s":"\ud800"}"#,
        r#"{"s":"\udc00"}"#,
        r#"{"s":"\ud800A"}"#,
        r#"{"a":1,"a":2}"#,
        r#"{"a":{"b":1,"b":1}}"#,
        "\u{feff}{}",
        "{} x",
        "{}{}",
        "{},",
        "{}\0",
        r#"{"n":01}"#,
        r#"{"n":NaN}"#,
        r#"{"n":Infinity}"#,
        r#"{"n":1.}"#,
        r#"{"n":.1}"#,
        r#"{"n":+1}"#,
        r#"{"a":1,}"#,
        r#"{"s":"tab	here"}"#,
        r#"{'a':1}"#,
        "{\"a\":1 /* c */}",
        "[]",
        "1",
        "\"s\"",
        "null",
        "",
        "{",
        "{\"a\":",
        &"[".repeat(100_000),
    ];
    for input in bad {
        let i = id();
        let r = call(&mut s, &insert("j", &i, input));
        assert_eq!(
            code(&r),
            ErrorCode::INVALID_DOCUMENT,
            "{:?}",
            &input[..input.len().min(40)]
        );
        assert_eq!(call(&mut s, &get("j", &i)), Response::Value(None));
    }
    // patches over the wire: not an object, a missing doc, a bad patch
    for p in ["[]", "null", "1", r#"{"a":1,"a":2}"#, "{} x"] {
        assert_eq!(
            code(&call(&mut s, &patch("j", "1", p))),
            ErrorCode::INVALID_DOCUMENT,
            "{p}"
        );
    }
    assert_eq!(
        code(&call(&mut s, &patch("j", "missing", "{}"))),
        ErrorCode::NOT_FOUND
    );
    // still alive
    assert_eq!(call(&mut s, &Request::Ping), Response::Pong);
}

// ------------------------------------------------------- patch semantics

#[test]
fn qa_patch_semantics() {
    let (_m, e) = mem(5);
    let cases: &[(&str, &str, &str)] = &[
        // RFC 7396 appendix A (object targets and patches only)
        (r#"{"a":"b"}"#, r#"{"a":"c"}"#, r#"{"a":"c"}"#),
        (r#"{"a":"b"}"#, r#"{"b":"c"}"#, r#"{"a":"b","b":"c"}"#),
        (r#"{"a":"b"}"#, r#"{"a":null}"#, r#"{}"#),
        (r#"{"a":"b","b":"c"}"#, r#"{"a":null}"#, r#"{"b":"c"}"#),
        (r#"{"a":["b"]}"#, r#"{"a":"c"}"#, r#"{"a":"c"}"#),
        (r#"{"a":"c"}"#, r#"{"a":["b"]}"#, r#"{"a":["b"]}"#),
        (
            r#"{"a":{"b":"c"}}"#,
            r#"{"a":{"b":"d","c":null}}"#,
            r#"{"a":{"b":"d"}}"#,
        ),
        (r#"{"a":[{"b":"c"}]}"#, r#"{"a":[1]}"#, r#"{"a":[1]}"#),
        (r#"{"e":null}"#, r#"{"a":1}"#, r#"{"e":null,"a":1}"#),
        (
            r#"{}"#,
            r#"{"a":{"bb":{"ccc":null}}}"#,
            r#"{"a":{"bb":{}}}"#,
        ),
        // nulls inside arrays are kept, not treated as deletes
        (
            r#"{}"#,
            r#"{"a":[null,{"x":null}]}"#,
            r#"{"a":[null,{"x":null}]}"#,
        ),
        // empty patch is a no-op
        (r#"{"a":1}"#, r#"{}"#, r#"{"a":1}"#),
        // deleting a missing key is a no-op
        (r#"{"a":1}"#, r#"{"zz":null}"#, r#"{"a":1}"#),
    ];
    for (n, (doc, p, want)) in cases.iter().enumerate() {
        let id = n.to_string();
        e.doc_insert("p", &id, &j(doc)).unwrap();
        let got = e.doc_patch("p", &id, &j(p)).unwrap();
        assert_eq!(got.to_json(), *want, "{doc} + {p}");
        assert_eq!(e.doc_get("p", &id).unwrap().unwrap().to_json(), *want);
        // idempotent
        let again = e.doc_patch("p", &id, &j(p)).unwrap();
        assert_eq!(again.to_json(), *want, "twice: {doc} + {p}");
    }
    for p in ["[]", "null", "1", r#""s""#] {
        assert!(
            matches!(e.doc_patch("p", "0", &j(p)), Err(DocError::Invalid(_))),
            "{p}"
        );
    }
    assert!(matches!(
        e.doc_patch("p", "nope", &j("{}")),
        Err(DocError::NotFound)
    ));
    // a patch can't make the stored doc deeper than a later read accepts
    e.doc_insert("p", "deep", &j(&nest(64))).unwrap();
    let mut pp = String::from(r#"{"a":"#);
    pp.push_str(&nest(63).replacen("{}", r#"{"b":{}}"#, 1));
    pp.push('}');
    if let Ok(v) = json::parse(&pp, Limits::default()) {
        let _ = e.doc_patch("p", "deep", &v);
        assert!(e.doc_get("p", "deep").is_ok(), "doc unreadable after patch");
    }
}

/// A merge patch can grow a document past the parser's 100k-item limit
/// while staying under the size limit; the stored doc must stay readable
/// (or the patch must be refused).
#[test]
fn qa_patch_past_the_item_limit_leaves_a_readable_document() {
    let (_m, e) = mem(6);
    let half = 60_000;
    let mk = |tag: &str| {
        let mut s = String::from("{");
        for i in 0..half {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!(r#""{tag}{i}":0"#));
        }
        s.push('}');
        s
    };
    e.doc_insert("big", "1", &j(&mk("a"))).unwrap();
    e.doc_insert("big", "2", &j("{}")).unwrap();
    let t = Instant::now();
    let r = e.doc_patch("big", "1", &j(&mk("b")));
    let took = t.elapsed();
    eprintln!(
        "patch of {half} keys onto {half} keys: {r:?} in {took:?}",
        r = r.as_ref().map(|_| ())
    );
    match r {
        Err(DocError::Invalid(_)) | Err(DocError::TooLarge(_)) => {}
        Ok(_) => {
            let g = e.doc_get("big", "1");
            assert!(
                g.is_ok(),
                "patch acked but the doc no longer reads: {:?}",
                g.err()
            );
            let sc = e.doc_scan("big", None, 10);
            assert!(
                sc.is_ok(),
                "one oversized doc breaks the collection scan: {:?}",
                sc.err()
            );
        }
        Err(err) => panic!("{err}"),
    }
}

/// merge_patch searches the target linearly per patch key: a single patch
/// must not hold a stripe lock for seconds.
#[test]
fn qa_patch_cost_is_not_quadratic() {
    let (_m, e) = mem(7);
    let n = 40_000;
    let mut doc = String::from("{");
    let mut p = String::from("{");
    for i in 0..n {
        if i > 0 {
            doc.push(',');
            p.push(',');
        }
        doc.push_str(&format!(r#""key-{i:08}":0"#));
        p.push_str(&format!(r#""key-{:08}":1"#, n + i));
    }
    doc.push('}');
    p.push('}');
    e.doc_insert("q", "1", &j(&doc)).unwrap();
    let patch = j(&p);
    let t = Instant::now();
    e.doc_patch("q", "1", &patch).unwrap();
    let took = t.elapsed();
    eprintln!("patch of {n} new keys onto {n} keys took {took:?}");
    assert!(
        took < Duration::from_secs(2),
        "a {n}-key patch took {took:?} under the stripe lock"
    );
}

// -------------------------------------------- reserved keys and the KV API

#[test]
fn qa_kv_api_never_sees_reserved_keys() {
    let (_m, e) = mem(8);
    e.put("", "empty").unwrap();
    e.put("\u{1}", "one").unwrap();
    e.put("\u{1}\0", "one-nul").unwrap();
    e.put("x", "x").unwrap();
    e.doc_insert("a", "1", &j("{}")).unwrap();
    e.doc_insert("d", "\u{1}", &j("{}")).unwrap();
    for k in ["\0", "\0d\0a\0", "\0d\0a\u{0}1", "\0c\0a", "\0\0"] {
        assert_eq!(
            e.put(k, "v").unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{k:?}"
        );
        assert_eq!(e.delete(k).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(e.get(k).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let mut b = WriteBatch::new();
        b.put("fine", "v");
        b.put(k, "v");
        assert!(e.write(b).is_err());
    }
    assert_eq!(
        e.get("fine").unwrap(),
        None,
        "a refused batch must write nothing"
    );
    let all = ["", "\u{1}", "\u{1}\0", "x"];
    let rng = |s: Option<&str>, en: Option<&str>| -> Vec<String> {
        e.scan_range(s, en)
            .unwrap()
            .iter()
            .unwrap()
            .map(|r| r.unwrap().0)
            .collect()
    };
    let bounds: [Option<&str>; 9] = [
        None,
        Some(""),
        Some("\0"),
        Some("\0d"),
        Some("\0\u{10ffff}"),
        Some("\u{1}"),
        Some("\u{1}\0"),
        Some("\u{1}\u{1}"),
        Some("y"),
    ];
    for &s in &bounds {
        for &en in &bounds {
            let want: Vec<String> = all
                .iter()
                .filter(|k| s.is_none_or(|s| **k >= s) && en.is_none_or(|en| **k < en))
                .map(|k| k.to_string())
                .collect();
            assert_eq!(rng(s, en), want, "[{s:?}, {en:?})");
        }
    }
    for p in ["", "\0", "\0d", "\0d\0a\0", "\0c"] {
        let got: Vec<String> = e
            .scan_prefix(p)
            .unwrap()
            .iter()
            .unwrap()
            .map(|r| r.unwrap().0)
            .collect();
        let want: Vec<String> = if p.is_empty() {
            all.iter().map(|s| s.to_string()).collect()
        } else {
            vec![]
        };
        assert_eq!(got, want, "prefix {p:?}");
    }
    e.flush().unwrap();
    e.compact().unwrap();
    assert_eq!(rng(None, None), all.to_vec());
}

#[test]
fn qa_kv_paging_over_the_wire_steps_over_the_reserved_gap() {
    let srv = start();
    let addr = srv.server.local_addr();
    let mut c = Client::connect(addr).unwrap();
    for i in 0..30 {
        c.insert("g", &format!("{i:02}"), "{}").unwrap();
    }
    let keys = ["", "\u{1}", "\u{1}\0", "\u{1}a", "b"];
    for k in keys {
        c.put(k, "v").unwrap();
    }
    for limit in [1u32, 2, 3] {
        let mut got = Vec::new();
        let mut start: Option<String> = None;
        let mut pages = 0;
        loop {
            pages += 1;
            assert!(pages < 100, "paging loops");
            let p = c.scan_page(start.as_deref(), None, limit).unwrap();
            got.extend(p.rows.into_iter().map(|(k, _)| k));
            match p.next {
                Some(n) => start = Some(n),
                None => break,
            }
        }
        assert_eq!(got, keys.to_vec(), "limit {limit}");
    }
    let all: Vec<String> = c.scan(..).map(|r| r.unwrap().0).collect();
    assert_eq!(all, keys.to_vec());
    // bounds straddling the gap, raw
    let mut s = raw(addr);
    for (st, en, want) in [
        (Some("\0"), Some("\u{1}"), vec![]),
        (Some("\0"), None, keys[1..].to_vec()),
        (None, Some("\0g"), vec![""]),
        (Some("\0d\0g\0"), Some("\0d\0g\u{1}"), vec![]),
        (Some(""), Some("\u{1}\0"), vec!["", "\u{1}"]),
    ] {
        let r = call(
            &mut s,
            &Request::Scan {
                start: st.map(Into::into),
                end: en.map(Into::into),
                limit: 1000,
            },
        );
        match r {
            Response::Rows { rows, .. } => {
                let got: Vec<String> = rows.into_iter().map(|(k, _)| k).collect();
                assert_eq!(got, want, "[{st:?}, {en:?})");
            }
            r => panic!("{r:?}"),
        }
    }
    // reserved keys over the wire
    for k in ["\0", "\0d\0g\u{0}00", "\0c\0g"] {
        for req in [
            Request::Get { key: k.into() },
            Request::Put {
                key: k.into(),
                value: "x".into(),
            },
            Request::Delete { key: k.into() },
        ] {
            assert_eq!(code(&call(&mut s, &req)), ErrorCode::BAD_REQUEST, "{k:?}");
        }
    }
    assert_eq!(c.get_doc("g", "00").unwrap().as_deref(), Some("{}"));
    assert_eq!(c.collections().unwrap(), vec!["g".to_string()]);
    match c.get("\0c\0g") {
        Err(Error::Server { code, .. }) => assert_eq!(code, ErrorCode::BAD_REQUEST),
        r => panic!("{r:?}"),
    }
}
