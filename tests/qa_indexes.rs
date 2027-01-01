//! QA for secondary indexes (#128): crashes at every write across doc
//! writes, create mid-backfill, drop/recreate and reopen while building;
//! writers racing a backfill; find against a brute-force filter over tricky
//! scalars; batch limits during backfill; engine drop with jobs running.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::cmp::Ordering as Ord_;
use std::collections::BTreeSet;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use youdaheDB::docs::{Cond, DocError, IndexState};
use youdaheDB::env::{
    Env, EnvFile, EnvListener, EnvLock, EnvRef, EnvStream, EnvThread, MemEnv, ThreadBody,
};
use youdaheDB::json::{self, Limits, Number, Value};
use youdaheDB::log::Logger;
use youdaheDB::Engine;

// ---------------------------------------------------------------- helpers

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ydb-qa-idx-{}-{tag}-{}",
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
    json::parse(s, Limits::default()).unwrap_or_else(|e| panic!("{s:?}: {e}"))
}

fn rng(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

// independent oracle: JSON type rank, then value
fn rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Bool(false) => 1,
        Value::Bool(true) => 2,
        Value::Number(_) => 3,
        Value::String(_) => 4,
        _ => 9,
    }
}
fn ocmp(a: &Value, b: &Value) -> Ord_ {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.cmp(y),
        (Value::String(x), Value::String(y)) => x.as_bytes().cmp(y.as_bytes()),
        _ => rank(a).cmp(&rank(b)),
    }
}
fn scalars_at<'v>(doc: &'v Value, path: &str) -> Vec<&'v Value> {
    let mut v = doc;
    for s in path.split('.') {
        match v.get(s) {
            Some(n) => v = n,
            None => return vec![],
        }
    }
    match v {
        Value::Object(_) => vec![],
        Value::Array(xs) => xs
            .iter()
            .filter(|x| !matches!(x, Value::Array(_) | Value::Object(_)))
            .collect(),
        s => vec![s],
    }
}
fn omatch(c: &Cond, v: &Value) -> bool {
    match c {
        Cond::Eq(x) => rank(x) == rank(v) && ocmp(v, x) == Ord_::Equal,
        Cond::Range { lower, upper } => {
            let t = lower.as_ref().or(upper.as_ref()).map(|(b, _)| rank(b));
            if Some(rank(v)) != t {
                return false;
            }
            let lo = lower.as_ref().is_none_or(|(b, inc)| match ocmp(v, b) {
                Ord_::Greater => true,
                Ord_::Equal => *inc,
                Ord_::Less => false,
            });
            let hi = upper.as_ref().is_none_or(|(b, inc)| match ocmp(v, b) {
                Ord_::Less => true,
                Ord_::Equal => *inc,
                Ord_::Greater => false,
            });
            lo && hi
        }
    }
}

fn all_docs(e: &Engine, coll: &str) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = e.doc_scan(coll, after.as_deref(), 500).unwrap();
        if page.is_empty() {
            return out;
        }
        after = Some(page.last().unwrap().0.clone());
        out.extend(page);
    }
}

// pages through a find; panics on a repeated id or a stuck cursor
fn find_all(
    e: &Engine,
    coll: &str,
    path: &str,
    c: &Cond,
    limit: usize,
    max_bytes: usize,
) -> Result<Vec<String>, DocError> {
    let mut ids = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..1_000_000 {
        let p = e.find(coll, path, c, after.as_deref(), limit, max_bytes)?;
        ids.extend(p.rows.into_iter().map(|(id, _)| id));
        match p.next {
            None => return Ok(ids),
            Some(n) => {
                if let Some(a) = &after {
                    assert!(&n > a, "cursor did not move: {a:?} -> {n:?}");
                }
                after = Some(n);
            }
        }
    }
    panic!("find never finished");
}

fn brute(docs: &[(String, Value)], path: &str, c: &Cond) -> BTreeSet<String> {
    docs.iter()
        .filter(|(_, d)| scalars_at(d, path).iter().any(|v| omatch(c, v)))
        .map(|(i, _)| i.clone())
        .collect()
}

// waits until no index of the collection is building or dropping
fn settle(e: &Engine, coll: &str) {
    let t = Instant::now();
    loop {
        let defs = e.indexes(coll).unwrap();
        if defs
            .iter()
            .all(|d| matches!(d.state, IndexState::Ready | IndexState::Failed(_)))
        {
            return;
        }
        assert!(
            t.elapsed() < Duration::from_secs(120),
            "indexes never settled: {defs:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

// every ready index equals one rebuilt from the documents, judged by an
// equality find for every distinct value the documents hold
fn check_indexes(e: &Engine, coll: &str, ctx: &str) {
    let docs = all_docs(e, coll);
    for def in e.indexes(coll).unwrap() {
        if def.state != IndexState::Ready {
            continue;
        }
        let mut values: Vec<Value> = Vec::new();
        for (_, d) in &docs {
            for v in scalars_at(d, &def.path) {
                if !values
                    .iter()
                    .any(|x| rank(x) == rank(v) && ocmp(x, v).is_eq())
                {
                    values.push(v.clone());
                }
            }
        }
        for v in values {
            let c = Cond::Eq(v.clone());
            let got = find_all(e, coll, &def.path, &c, 7, usize::MAX).unwrap();
            let set: BTreeSet<String> = got.iter().cloned().collect();
            assert_eq!(set.len(), got.len(), "{ctx}: duplicate ids for {v:?}");
            assert_eq!(
                set,
                brute(&docs, &def.path, &c),
                "{ctx}: index {:?} = {}",
                def.path,
                v.to_json()
            );
        }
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

// ------------------------------------------- crash at every write

#[derive(Clone)]
enum Op {
    Ins(String, String),
    Up(String, String),
    Pat(String, String),
    Del(String),
    Create(&'static str),
    Drop(&'static str),
    Flush,
    Settle,
}

const C: &str = "c";

fn run(e: &Engine, op: &Op, dead: &dyn Fn() -> bool) -> Result<(), String> {
    let s = |r: Result<(), DocError>| r.map_err(|e| e.to_string());
    match op {
        Op::Ins(i, d) => s(e.doc_insert(C, i, &j(d))),
        Op::Up(i, d) => s(e.doc_upsert(C, i, &j(d))),
        Op::Pat(i, d) => s(e.doc_patch(C, i, &j(d)).map(|_| ())),
        Op::Del(i) => s(e.doc_delete(C, i).map(|_| ())),
        Op::Create(p) => s(e.create_index(C, p)),
        Op::Drop(p) => s(e.drop_index(C, p)),
        Op::Flush => e.flush().map_err(|e| e.to_string()),
        Op::Settle => {
            let t = Instant::now();
            loop {
                if dead() {
                    return Err("dead while settling".into());
                }
                let defs = e.indexes(C).map_err(|e| e.to_string())?;
                if defs
                    .iter()
                    .all(|d| matches!(d.state, IndexState::Ready | IndexState::Failed(_)))
                {
                    return Ok(());
                }
                if t.elapsed() > Duration::from_secs(5) {
                    return Err(format!("settle timed out: {defs:?}"));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn doc(i: usize, salt: usize) -> String {
    format!(
        r#"{{"v":{},"tags":["t{}","t{}",{}],"a":{{"b":"s{}"}}}}"#,
        (i + salt) % 7,
        i % 5,
        (i + salt) % 3,
        i % 2,
        i % 4
    )
}

fn workload() -> Vec<Op> {
    let mut ops = Vec::new();
    for i in 0..70 {
        ops.push(Op::Ins(format!("d{i:02}"), doc(i, 0)));
    }
    ops.push(Op::Create("v"));
    ops.push(Op::Up("d05".into(), doc(5, 3)));
    ops.push(Op::Del("d10".into()));
    ops.push(Op::Ins("d70".into(), doc(70, 0)));
    ops.push(Op::Pat("d20".into(), r#"{"v":"x"}"#.into()));
    ops.push(Op::Create("tags"));
    ops.push(Op::Pat("d65".into(), r#"{"tags":null}"#.into()));
    ops.push(Op::Flush);
    ops.push(Op::Drop("v"));
    ops.push(Op::Create("v"));
    ops.push(Op::Pat("d30".into(), r#"{"v":[1,1.0,2,"x"]}"#.into()));
    ops.push(Op::Del("d31".into()));
    ops.push(Op::Up("d71".into(), doc(71, 1)));
    ops.push(Op::Settle);
    ops.push(Op::Drop("tags"));
    ops.push(Op::Create("a.b"));
    ops.push(Op::Pat("d40".into(), r#"{"a":{"b":["s9","s1"]}}"#.into()));
    ops.push(Op::Drop("v"));
    ops.push(Op::Create("tags"));
    ops.push(Op::Create("v"));
    ops.push(Op::Settle);
    ops
}

type DocState = Vec<(String, String)>;

fn doc_state(e: &Engine) -> DocState {
    all_docs(e, C)
        .into_iter()
        .map(|(i, d)| (i, d.to_json()))
        .collect()
}

fn live_paths(ops: &[Op]) -> BTreeSet<&'static str> {
    let mut s = BTreeSet::new();
    for op in ops {
        match op {
            Op::Create(p) => {
                s.insert(*p);
            }
            Op::Drop(p) => {
                s.remove(p);
            }
            _ => {}
        }
    }
    s
}

#[test]
fn crash_at_every_write_keeps_indexes_exact() {
    let ops = workload();
    let mut states = Vec::new();
    {
        let m = Arc::new(MemEnv::new(5));
        let env: EnvRef = m;
        let e = Engine::open_with_env(&env, "db").unwrap();
        states.push(doc_state(&e));
        for op in &ops {
            run(&e, op, &|| false).unwrap();
            states.push(doc_state(&e));
        }
        check_indexes(&e, C, "reference");
    }
    let mut budget = 0u64;
    loop {
        let m = Arc::new(MemEnv::new(5));
        let dying = Arc::new(Dying {
            mem: m.clone(),
            budget: Mutex::new(budget),
            dead: AtomicBool::new(false),
            ticks: AtomicU64::new(0),
        });
        let env: EnvRef = Arc::new(DEnv(dying.clone()));
        let mut done = 0;
        if let Ok(e) = Engine::open_with_env(&env, "db") {
            let d2 = dying.clone();
            let is_dead = move || d2.dead.load(Ordering::SeqCst);
            for op in &ops {
                if let Err(err) = run(&e, op, &is_dead) {
                    if !dying.dead.load(Ordering::SeqCst) {
                        panic!("budget {budget}: op {done} failed without a crash: {err}");
                    }
                    break;
                }
                done += 1;
            }
            // engine drop must return even with the jobs thread mid-work
        }
        let finished = done == ops.len();
        let menv: EnvRef = m.clone();
        let e = Engine::open_with_env(&menv, "db")
            .unwrap_or_else(|err| panic!("budget {budget}: reopen failed: {err}"));
        settle(&e, C);
        let got = doc_state(&e);
        assert!(
            got == states[done] || (!finished && got == states[done + 1]),
            "budget {budget}: documents differ after {done} acked ops"
        );
        let defs = e.indexes(C).unwrap();
        for d in &defs {
            assert_eq!(d.state, IndexState::Ready, "budget {budget}: {defs:?}");
        }
        let paths: BTreeSet<&str> = defs.iter().map(|d| d.path.as_str()).collect();
        let want = live_paths(&ops[..done]);
        let want2 = live_paths(&ops[..(done + 1).min(ops.len())]);
        assert!(
            paths == want || (!finished && paths == want2),
            "budget {budget}: {done} acked, indexes {paths:?}, want {want:?}"
        );
        check_indexes(&e, C, &format!("budget {budget}, {done} acked"));
        if finished {
            eprintln!("crash test: {budget} budgets");
            return;
        }
        budget += 1;
        assert!(budget < 20_000, "workload never finished");
    }
}

// ------------------------------------------- brute force

fn pool() -> Vec<Value> {
    let base: String = (0..256).map(|i| char::from(b'1' + (i % 9) as u8)).collect();
    let mut nums: Vec<String> = [
        "0",
        "-0",
        "0.0",
        "-0.0e-9",
        "1",
        "1.0",
        "1e0",
        "10e-1",
        "0.1e1",
        "-1",
        "-1.0",
        "2.5",
        "-2.5",
        "-25",
        "-2.5e1",
        "9.99",
        "10",
        "1e18",
        "1e17",
        "-1e18",
        "1e999999999999999999",
        "10e999999999999999998",
        "-1e999999999999999999",
        "1e-999999999999999999",
        "-1e-999999999999999999",
        "5e999999999999999998",
        "123456789012345678901234567890",
        "123456789012345678901234567891",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for tail in ["", "1", "11111", "2", "9999"] {
        nums.push(format!("{base}{tail}"));
        nums.push(format!("-{base}{tail}"));
        nums.push(format!("0.{base}{tail}"));
        nums.push(format!("-{base}{tail}e-300"));
    }
    let mut base2 = base.clone();
    base2.replace_range(255..256, "9");
    nums.push(format!("{base2}1"));
    nums.push(format!("-{base2}1"));
    let x128 = "x".repeat(128);
    let strs: Vec<String> = vec![
        "".into(),
        "a".into(),
        "\0".into(),
        "\u{1}".into(),
        "\u{1}\u{1}".into(),
        "\u{1}\u{2}".into(),
        "\u{1}\u{3}".into(),
        "\u{2}".into(),
        "\u{3}".into(),
        "a\0".into(),
        "a\0b".into(),
        "a\u{1}".into(),
        "\u{10FFFF}".into(),
        "a\u{10FFFF}".into(),
        "\u{10FFFF}\u{10FFFF}".into(),
        "é".into(),
        "x".repeat(127),
        x128.clone(),
        format!("{x128}\0"),
        format!("{x128}\u{1}"),
        format!("{x128}\u{2}"),
        format!("{x128}a"),
        format!("{x128}b"),
        format!("{x128}\u{10FFFF}"),
        "x".repeat(129),
        "x".repeat(300),
        format!("{}\0zzz", "x".repeat(127)),
        format!("{}\u{10FFFF}yyyy", "x".repeat(127)),
        "\u{1}".repeat(130),
        "\0".repeat(130),
        "\u{10FFFF}".repeat(130),
        "y".repeat(200),
    ];
    let mut out = vec![Value::Null, Value::Bool(false), Value::Bool(true)];
    out.extend(nums.iter().map(|n| j(n)));
    out.extend(strs.into_iter().map(Value::String));
    out
}

fn random_field(s: &mut u64, pool: &[Value]) -> Option<Value> {
    let pick = |s: &mut u64| pool[(rng(s) % pool.len() as u64) as usize].clone();
    match rng(s) % 8 {
        0 => None,
        1 => Some(Value::Object(vec![("k".into(), pick(s))])),
        2..=4 => {
            let n = rng(s) % 6;
            let mut xs: Vec<Value> = (0..n).map(|_| pick(s)).collect();
            if rng(s).is_multiple_of(4) {
                xs.push(Value::Array(vec![pick(s)]));
            }
            Some(Value::Array(xs))
        }
        _ => Some(pick(s)),
    }
}

fn random_doc(s: &mut u64, pool: &[Value]) -> Value {
    let mut m = vec![("n".to_string(), Value::Number(Number::parse("1").unwrap()))];
    if let Some(f) = random_field(s, pool) {
        m.push(("v".into(), f));
    }
    Value::Object(m)
}

fn random_cond(s: &mut u64, pool: &[Value]) -> Cond {
    let pick = |s: &mut u64| pool[(rng(s) % pool.len() as u64) as usize].clone();
    if rng(s).is_multiple_of(3) {
        return Cond::Eq(pick(s));
    }
    let a = pick(s);
    // a second bound of the same type
    let same: Vec<&Value> = pool.iter().filter(|x| rank(x) == rank(&a)).collect();
    let b = same[(rng(s) % same.len() as u64) as usize].clone();
    let (lo, hi) = if ocmp(&a, &b).is_le() { (a, b) } else { (b, a) };
    let li = rng(s).is_multiple_of(2);
    let hi_inc = rng(s).is_multiple_of(2);
    match rng(s) % 3 {
        0 => Cond::Range {
            lower: Some((lo, li)),
            upper: None,
        },
        1 => Cond::Range {
            lower: None,
            upper: Some((hi, hi_inc)),
        },
        _ => Cond::Range {
            lower: Some((lo, li)),
            upper: Some((hi, hi_inc)),
        },
    }
}

fn compare_finds(e: &Engine, s: &mut u64, pool: &[Value], n: usize, ctx: &str) {
    let docs = all_docs(e, C);
    for k in 0..n {
        let c = random_cond(s, pool);
        let limit = 1 + (rng(s) % 4) as usize;
        let max_bytes = if rng(s).is_multiple_of(2) {
            1
        } else {
            usize::MAX
        };
        let got = find_all(e, C, "v", &c, limit, max_bytes)
            .unwrap_or_else(|err| panic!("{ctx} #{k}: {c:?}: {err}"));
        let set: BTreeSet<String> = got.iter().cloned().collect();
        assert_eq!(
            set.len(),
            got.len(),
            "{ctx} #{k}: duplicates for {c:?}: {got:?}"
        );
        let want = brute(&docs, "v", &c);
        if set != want {
            let missing: Vec<_> = want.difference(&set).collect();
            let extra: Vec<_> = set.difference(&want).collect();
            panic!("{ctx} #{k}: {c:?}\n missing {missing:?}\n extra {extra:?}");
        }
    }
}

#[test]
fn find_matches_brute_force_over_tricky_scalars() {
    let pool = pool();
    let m = Arc::new(MemEnv::new(9));
    let env: EnvRef = m.clone();
    let e = Engine::open_with_env(&env, "db").unwrap();
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    for i in 0..250 {
        e.doc_insert(C, &format!("{i:04}"), &random_doc(&mut s, &pool))
            .unwrap();
    }
    e.create_index(C, "v").unwrap();
    for i in 250..500 {
        e.doc_insert(C, &format!("{i:04}"), &random_doc(&mut s, &pool))
            .unwrap();
    }
    settle(&e, C);
    assert_eq!(e.indexes(C).unwrap()[0].state, IndexState::Ready);
    compare_finds(&e, &mut s, &pool, 600, "after build");
    // every pool value as equality, tiny pages
    let docs = all_docs(&e, C);
    for v in &pool {
        let c = Cond::Eq(v.clone());
        let got: BTreeSet<String> = find_all(&e, C, "v", &c, 1, 1)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(got, brute(&docs, "v", &c), "eq {}", v.to_json());
    }
    // writers maintain it
    for k in 0..400 {
        let id = format!("{:04}", rng(&mut s) % 520);
        match rng(&mut s) % 4 {
            0 => {
                e.doc_delete(C, &id).unwrap();
            }
            1 => {
                let p = random_doc(&mut s, &pool);
                let _ = e.doc_patch(C, &id, &p);
            }
            _ => e.doc_upsert(C, &id, &random_doc(&mut s, &pool)).unwrap(),
        }
        if k % 100 == 99 {
            e.flush().unwrap();
        }
    }
    compare_finds(&e, &mut s, &pool, 600, "after writes");
    drop(e);
    let e = Engine::open_with_env(&env, "db").unwrap();
    compare_finds(&e, &mut s, &pool, 300, "after reopen");
    // mixed-type bounds are refused
    let err = e
        .find(
            C,
            "v",
            &Cond::Range {
                lower: Some((j("1"), true)),
                upper: Some((j("\"a\""), true)),
            },
            None,
            10,
            usize::MAX,
        )
        .unwrap_err();
    assert!(matches!(err, DocError::Invalid(_)), "{err:?}");
}

// a document with many matching array elements is returned once even when
// every page holds a single entry
#[test]
fn multikey_dedupe_across_tiny_pages() {
    let m = Arc::new(MemEnv::new(3));
    let env: EnvRef = m;
    let e = Engine::open_with_env(&env, "db").unwrap();
    e.create_index(C, "v").unwrap();
    settle(&e, C);
    let arr: Vec<String> = (0..300).map(|i| format!("{}", i % 150)).collect();
    e.doc_insert(C, "a", &j(&format!(r#"{{"v":[{}]}}"#, arr.join(","))))
        .unwrap();
    e.doc_insert(C, "b", &j(r#"{"v":[149,0,75,75.0,7.5e1]}"#))
        .unwrap();
    e.doc_insert(C, "c", &j(r#"{"v":[1e999999999999999999,-0,0]}"#))
        .unwrap();
    for (c, want) in [
        (
            Cond::Range {
                lower: Some((j("0"), true)),
                upper: None,
            },
            vec!["a", "b", "c"],
        ),
        (
            Cond::Range {
                lower: Some((j("75"), true)),
                upper: Some((j("75"), true)),
            },
            vec!["a", "b"],
        ),
        (Cond::Eq(j("0.0")), vec!["a", "b", "c"]),
        (
            Cond::Range {
                lower: Some((j("1e18"), false)),
                upper: None,
            },
            vec!["c"],
        ),
    ] {
        let got = find_all(&e, C, "v", &c, 1, 1).unwrap();
        let mut sorted = got.clone();
        sorted.sort();
        assert_eq!(sorted, want, "{c:?} -> {got:?}");
    }
}

// ------------------------------------------- races

fn wait_ready_all(e: &Engine, coll: &str) {
    settle(e, coll);
    for d in e.indexes(coll).unwrap() {
        assert_eq!(d.state, IndexState::Ready, "{d:?}");
    }
}

#[test]
fn heavy_writers_during_backfill_and_recreate() {
    let dir = tmp("race");
    let _d = Dir(dir.clone());
    let e = Engine::open(dir.join("db").to_str().unwrap()).unwrap();
    for i in 0..4000usize {
        e.doc_insert(C, &format!("{i:05}"), &j(&doc(i, 0))).unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..6u64)
        .map(|w| {
            let e = e.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut s = 0x1234_5678 + w * 7919;
                let mut n = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    let i = (rng(&mut s) % 4500) as usize;
                    let id = format!("{i:05}");
                    match rng(&mut s) % 5 {
                        0 => {
                            e.doc_delete(C, &id).unwrap();
                        }
                        1 => {
                            let _ = e.doc_insert(C, &id, &j(&doc(i, n as usize)));
                        }
                        2 => {
                            let p = format!(r#"{{"v":{},"tags":["t{}"]}}"#, rng(&mut s) % 9, n % 6);
                            let _ = e.doc_patch(C, &id, &j(&p));
                        }
                        _ => e.doc_upsert(C, &id, &j(&doc(i, n as usize))).unwrap(),
                    }
                    n += 1;
                }
                n
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(20));
    e.create_index(C, "v").unwrap();
    e.create_index(C, "tags").unwrap();
    std::thread::sleep(Duration::from_millis(30));
    e.drop_index(C, "v").unwrap();
    e.create_index(C, "v").unwrap();
    e.create_index(C, "a.b").unwrap();
    wait_ready_all(&e, C);
    std::thread::sleep(Duration::from_millis(50));
    stop.store(true, Ordering::SeqCst);
    let total: u64 = writers.into_iter().map(|t| t.join().unwrap()).sum();
    eprintln!("writers did {total} ops");
    check_indexes(&e, C, "after race");
    let paths: BTreeSet<String> = e.indexes(C).unwrap().into_iter().map(|d| d.path).collect();
    assert_eq!(
        paths,
        ["a.b", "tags", "v"].iter().map(|s| s.to_string()).collect()
    );
    drop(e);
    let e = Engine::open(dir.join("db").to_str().unwrap()).unwrap();
    wait_ready_all(&e, C);
    check_indexes(&e, C, "after race + reopen");
}

// a writer failing a building index (too many entries) racing the backfill
// finishing: the cache and the disk must agree, and a ready index must
// hold every document
#[test]
fn writer_failing_building_index_races_ready() {
    let mut odd = Vec::new();
    for round in 0..150u64 {
        let m = Arc::new(MemEnv::new(round));
        let env: EnvRef = m.clone();
        let e = Engine::open_with_env(&env, "db").unwrap();
        for i in 0..(round % 40) {
            e.doc_insert(C, &format!("d{i}"), &j(r#"{"v":1}"#)).unwrap();
        }
        let big: Vec<String> = (0..2001).map(|i| i.to_string()).collect();
        let big = j(&format!(r#"{{"v":[{}]}}"#, big.join(",")));
        let e2 = e.clone();
        let w = std::thread::spawn(move || {
            for k in 0..20 {
                let _ = e2.doc_upsert(C, &format!("big{k}"), &big);
            }
        });
        e.create_index(C, "v").unwrap();
        w.join().unwrap();
        settle(&e, C);
        let before = e.indexes(C).unwrap()[0].state.clone();
        if before == IndexState::Ready {
            check_indexes(&e, C, &format!("round {round}"));
        }
        drop(e);
        let e = Engine::open_with_env(&env, "db").unwrap();
        settle(&e, C);
        let after = e.indexes(C).unwrap()[0].state.clone();
        if std::mem::discriminant(&before) != std::mem::discriminant(&after) {
            odd.push(format!("round {round}: cache {before:?}, disk {after:?}"));
        }
        if after == IndexState::Ready {
            check_indexes(&e, C, &format!("round {round} reopened"));
        }
    }
    assert!(odd.is_empty(), "{odd:#?}");
}

// ------------------------------------------- limits

// Each document alone fits the batch limit with its entries (a ready index
// accepts it), but a backfill chunk of 32 such documents doesn't.
#[test]
fn backfill_of_docs_a_ready_index_accepts() {
    let m = Arc::new(MemEnv::new(1));
    let env: EnvRef = m;
    let e = Engine::open_with_env(&env, "db").unwrap();
    let arr: Vec<String> = (0..1990).map(|i| i.to_string()).collect();
    let d = j(&format!(r#"{{"v":[{}]}}"#, arr.join(",")));
    // the same documents through a ready index: accepted
    e.create_index("ready", "v").unwrap();
    settle(&e, "ready");
    for i in 0..40 {
        let id = format!("{i:03}{}", "i".repeat(500));
        e.doc_insert("ready", &id, &d).unwrap();
        e.doc_insert(C, &id, &d).unwrap();
    }
    assert_eq!(e.indexes("ready").unwrap()[0].state, IndexState::Ready);
    // and through a backfill
    e.create_index(C, "v").unwrap();
    settle(&e, C);
    let st = e.indexes(C).unwrap()[0].state.clone();
    assert_eq!(
        st,
        IndexState::Ready,
        "backfill refused documents writers accept"
    );
}

// ------------------------------------------- shutdown

#[test]
fn engine_drop_during_backfill_and_cleanup_returns() {
    let dir = tmp("drop");
    let _d = Dir(dir.clone());
    let path = dir.join("db").to_str().unwrap().to_string();
    {
        let e = Engine::open(&path).unwrap();
        for i in 0..6000usize {
            let tags: Vec<String> = (0..12)
                .map(|k| format!("\"t{}\"", (i * 7 + k) % 500))
                .collect();
            e.doc_insert(
                C,
                &format!("{i:05}"),
                &j(&format!(
                    r#"{{"v":{},"tags":[{}],"w":"{}"}}"#,
                    i % 50,
                    tags.join(","),
                    i % 13
                )),
            )
            .unwrap();
        }
        e.create_index(C, "tags").unwrap();
        wait_ready_all(&e, C);
        e.drop_index(C, "tags").unwrap(); // cleanup starts
        e.create_index(C, "v").unwrap(); // backfill starts
        e.create_index(C, "w").unwrap();
        let (tx, rx) = mpsc::channel();
        let t = std::thread::spawn(move || {
            drop(e);
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(30))
            .expect("engine drop hung with the jobs thread running");
        t.join().unwrap();
    }
    let e = Engine::open(&path).unwrap();
    wait_ready_all(&e, C);
    let paths: BTreeSet<String> = e.indexes(C).unwrap().into_iter().map(|d| d.path).collect();
    assert_eq!(paths, ["v", "w"].iter().map(|s| s.to_string()).collect());
    check_indexes(&e, C, "after shutdown mid-jobs");
    e.create_index(C, "tags").unwrap();
    // and drop the engine right after a recreate, again
    drop(e);
    let e = Engine::open(&path).unwrap();
    wait_ready_all(&e, C);
    check_indexes(&e, C, "recreated tags");
}

// unused-import guard for the dying env copy
#[allow(dead_code)]
fn _uses(_: &Path, _: SocketAddr) {}

// limit 0 over the wire reaches the engine as 0 (the server only caps it
// from above): the page must not claim the range is done
#[test]
fn find_limit_zero_does_not_end_the_range() {
    let m = Arc::new(MemEnv::new(2));
    let env: EnvRef = m;
    let e = Engine::open_with_env(&env, "db").unwrap();
    e.create_index(C, "v").unwrap();
    for i in 0..3 {
        e.doc_insert(C, &format!("d{i}"), &j(r#"{"v":1}"#)).unwrap();
    }
    settle(&e, C);
    let p = e.find(C, "v", &Cond::Eq(j("1")), None, 0, usize::MAX);
    match p {
        Err(DocError::Invalid(_)) => {}
        Ok(p) => assert!(
            !p.rows.is_empty() || p.next.is_some(),
            "limit 0: no rows and next None, though 3 documents match"
        ),
        Err(other) => panic!("{other:?}"),
    }
}
