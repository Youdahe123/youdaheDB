#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::needless_range_loop
)]
//! QA for batch writes (#70): adversarial tests against WriteBatch atomicity
//! (crash and readers), ordering, the group-fill caps, validation limits,
//! stalls, leader panics, and damaged logs holding multi-entry batch frames.
//!
//! Runs on MemEnv behind `QaEnv` (same design as tests/qa_group_commit.rs):
//! it can hold WAL or SSTable fsyncs, panic inside a WAL fsync, fail SSTable
//! fsyncs, and lose power at the Nth sync point atomically with respect to
//! every other env call.

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use youdaheDB::env::{Env, EnvFile, EnvLock, EnvRef, EnvThread, MemEnv, ThreadBody};
use youdaheDB::log::Logger;
use youdaheDB::{Engine, WriteBatch};

const DIR: &str = "/db";
const MAX_BATCH_BODY: usize = 16 * 1024 * 1024;
const MIB4: usize = 4 * 1024 * 1024;

fn seg(n: u64) -> PathBuf {
    PathBuf::from(DIR).join(format!("wal-{n:06}.log"))
}

// ---------------------------------------------------------------- env rig

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Wal,
    Sst,
    Other,
}

fn kind_of(path: &Path) -> Kind {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.starts_with("wal-") {
        Kind::Wal
    } else if name.starts_with("sst-") {
        Kind::Sst
    } else {
        Kind::Other
    }
}

#[derive(Default)]
struct Ctl {
    dead: RwLock<bool>,
    syncs: AtomicUsize,
    wal_syncs: AtomicUsize,
    sst_syncs: AtomicUsize,
    // the sync point with this 1-based number loses power (0 = never)
    crash_at: AtomicUsize,
    // the WAL fsync with this 1-based number panics (0 = never)
    panic_wal_at: AtomicUsize,
    // every SSTable fsync fails while set
    fail_sst: AtomicBool,
    // the WAL fsync with this 1-based number fails with InvalidInput (EINVAL)
    einval_wal_at: AtomicUsize,
    // (hold WAL fsyncs, hold SSTable fsyncs)
    hold: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl Ctl {
    fn hold_wal(&self, on: bool) {
        self.hold.lock().unwrap().0 = on;
        self.cv.notify_all();
    }
    fn hold_sst(&self, on: bool) {
        self.hold.lock().unwrap().1 = on;
        self.cv.notify_all();
    }
    fn wait_for(&self, counter: &AtomicUsize, n: usize) {
        let mut g = self.hold.lock().unwrap();
        let mut waited = 0;
        while counter.load(SeqCst) < n {
            waited += 1;
            assert!(waited < 3000, "waited 30s for sync #{n}");
            g = self
                .cv
                .wait_timeout(g, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }
    fn alive<T>(&self, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let dead = self.dead.read().unwrap_or_else(|e| e.into_inner());
        if *dead {
            return Err(io::Error::other("power lost"));
        }
        f()
    }
    fn sync_point(
        &self,
        mem: &MemEnv,
        kind: Kind,
        f: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        {
            let mut g = self.hold.lock().unwrap();
            let n = match kind {
                Kind::Wal => self.wal_syncs.fetch_add(1, SeqCst) + 1,
                Kind::Sst => self.sst_syncs.fetch_add(1, SeqCst) + 1,
                Kind::Other => 0,
            };
            self.cv.notify_all();
            while (kind == Kind::Wal && g.0) || (kind == Kind::Sst && g.1) {
                g = self.cv.wait(g).unwrap();
            }
            drop(g);
            if kind == Kind::Wal && self.panic_wal_at.load(SeqCst) == n {
                panic!("injected panic inside WAL fsync #{n}");
            }
            if kind == Kind::Wal && self.einval_wal_at.load(SeqCst) == n {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "injected EINVAL from fsync",
                ));
            }
            if kind == Kind::Sst && self.fail_sst.load(SeqCst) {
                return Err(io::Error::other("injected sstable fsync failure"));
            }
        }
        let n = self.syncs.fetch_add(1, SeqCst) + 1;
        if self.crash_at.load(SeqCst) == n {
            let mut dead = self.dead.write().unwrap_or_else(|e| e.into_inner());
            if !*dead {
                *dead = true;
                mem.crash();
            }
            return Err(io::Error::other("power lost during sync"));
        }
        self.alive(f)
    }
}

struct QaFile {
    inner: Box<dyn EnvFile>,
    kind: Kind,
    mem: Arc<MemEnv>,
    ctl: Arc<Ctl>,
}

impl Read for QaFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}
impl Write for QaFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let inner = &mut self.inner;
        self.ctl.alive(|| inner.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
impl Seek for QaFile {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}
impl EnvFile for QaFile {
    fn sync_all(&self) -> io::Result<()> {
        self.ctl
            .sync_point(&self.mem, self.kind, || self.inner.sync_all())
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.ctl.alive(|| self.inner.set_len(len))
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
}

struct QaEnv {
    mem: Arc<MemEnv>,
    ctl: Arc<Ctl>,
}

impl QaEnv {
    fn wrap(&self, path: &Path, f: io::Result<Box<dyn EnvFile>>) -> io::Result<Box<dyn EnvFile>> {
        Ok(Box::new(QaFile {
            inner: f?,
            kind: kind_of(path),
            mem: self.mem.clone(),
            ctl: self.ctl.clone(),
        }))
    }
}

impl Env for QaEnv {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.wrap(path, self.mem.open_read(path))
    }
    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        let f = self.ctl.alive(|| self.mem.open_rw(path));
        self.wrap(path, f)
    }
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        let f = self.ctl.alive(|| self.mem.open_append(path));
        self.wrap(path, f)
    }
    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        let f = self.ctl.alive(|| self.mem.create_truncate(path));
        self.wrap(path, f)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.ctl.alive(|| self.mem.rename(from, to))
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.ctl.alive(|| self.mem.remove_file(path))
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.mem.read_dir(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.ctl.alive(|| self.mem.create_dir_all(path))
    }
    fn exists(&self, path: &Path) -> bool {
        self.mem.exists(path)
    }
    fn is_plain_file(&self, path: &Path) -> io::Result<bool> {
        self.mem.is_plain_file(path)
    }
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.mem.real_path(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.ctl
            .sync_point(&self.mem, Kind::Other, || self.mem.sync_dir(path))
    }
    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.ctl.alive(|| self.mem.lock_file(path))
    }
    fn now(&self) -> Duration {
        self.mem.now()
    }

    fn logger(&self) -> &Logger {
        self.mem.logger()
    }
    fn next_u64(&self) -> u64 {
        self.mem.next_u64()
    }
    fn spawn(&self, name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
        self.mem.spawn(name, body)
    }
    fn sleep(&self, d: Duration) {
        self.mem.sleep(d)
    }
    fn listen(
        &self,
        addr: std::net::SocketAddr,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvListener>> {
        self.mem.listen(addr)
    }
    fn connect(
        &self,
        addr: std::net::SocketAddr,
        timeout: Duration,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvStream>> {
        self.mem.connect(addr, timeout)
    }
    fn fill_secure_random(&self, buf: &mut [u8]) -> std::io::Result<()> {
        self.mem.fill_secure_random(buf)
    }
    fn create_private(
        &self,
        path: &std::path::Path,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvFile>> {
        self.mem.create_private(path)
    }
    fn is_private(&self, path: &std::path::Path) -> std::io::Result<bool> {
        self.mem.is_private(path)
    }
}

struct Rig {
    mem: Arc<MemEnv>,
    ctl: Arc<Ctl>,
    env: EnvRef,
}

impl Rig {
    fn new(seed: u64) -> Self {
        Self::on(Arc::new(MemEnv::new(seed)))
    }
    fn on(mem: Arc<MemEnv>) -> Self {
        let ctl = Arc::new(Ctl::default());
        let env: EnvRef = Arc::new(QaEnv {
            mem: mem.clone(),
            ctl: ctl.clone(),
        });
        Rig { mem, ctl, env }
    }
    fn try_open(&self) -> io::Result<Engine> {
        Engine::open_with_env(&self.env, DIR)
    }
    fn open(&self) -> Engine {
        self.try_open().unwrap()
    }
    // power loss, then a new process on the same disk
    fn crash(&self) -> Rig {
        self.mem.crash();
        Rig::on(self.mem.clone())
    }
    // a clean restart (no power loss): a new process on the same disk
    fn restart(&self) -> Rig {
        Rig::on(self.mem.clone())
    }
    fn wal_syncs(&self) -> usize {
        self.ctl.wal_syncs.load(SeqCst)
    }
}

fn spawn_timed<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> mpsc::Receiver<Result<T, String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| {
            p.downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default()
        });
        let _ = tx.send(r);
    });
    rx
}

fn wait<T>(rx: &mpsc::Receiver<Result<T, String>>, what: &str) -> Result<T, String> {
    rx.recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|_| panic!("{what}: hung for 60s (deadlock?)"))
}

fn wait_queued(db: &Engine, n: usize) {
    let mut spins = 0u64;
    while db.queued_requests() < n {
        spins += 1;
        assert!(spins < 50_000_000, "never saw {n} queued requests");
        thread::yield_now();
    }
}

fn scan_all(db: &Engine) -> BTreeMap<String, String> {
    let scan = db.scan().unwrap();
    let out = scan.iter().unwrap().map(|r| r.unwrap()).collect();
    out
}

fn batch_of(pairs: &[(String, Option<String>)]) -> WriteBatch {
    let mut b = WriteBatch::new();
    for (k, v) in pairs {
        match v {
            Some(v) => b.put(k, v),
            None => b.delete(k),
        };
    }
    b
}

// ------------------------------------------- crash at every sync point

// Two batch writers, two single-put writers and a flush/compact thread run
// until power is lost at sync point `k`, for every k a full run reaches.
// After reopen: every acked batch and put is there, no batch is partial,
// each writer's batches form a prefix, and in-batch deletes/overwrites
// agree with which batches landed.
#[test]
fn qa_crash_at_every_sync_point_keeps_batches_whole_and_acked_writes() {
    const BATCH_THREADS: usize = 2;
    const PUT_THREADS: usize = 2;
    const OPS: usize = 30;
    const KEYS: usize = 6;
    let pad = "q".repeat(12 * 1024);

    let run = |k: usize, seed: u64| -> (usize, bool) {
        let rig = Rig::new(seed);
        let db = rig.open();
        let base = rig.ctl.syncs.load(SeqCst);
        rig.ctl.crash_at.store(base + k, SeqCst);
        let acked: Arc<Vec<AtomicUsize>> = Arc::new(
            (0..BATCH_THREADS + PUT_THREADS)
                .map(|_| AtomicUsize::new(0))
                .collect(),
        );
        let done = Arc::new(AtomicBool::new(false));
        let mut hs = Vec::new();
        for t in 0..BATCH_THREADS {
            let (db, acked, pad) = (db.clone(), acked.clone(), pad.clone());
            hs.push(thread::spawn(move || {
                for j in 0..OPS {
                    let mut b = WriteBatch::new();
                    for i in 0..KEYS {
                        b.put(&format!("b{t}-{j:03}-{i}"), &format!("{t}-{j}-{pad}"));
                    }
                    if j > 0 {
                        b.delete(&format!("b{t}-{:03}-0", j - 1));
                    }
                    b.put(&format!("b{t}-last"), &j.to_string());
                    if db.write(b).is_err() {
                        return;
                    }
                    acked[t].store(j + 1, SeqCst);
                }
            }));
        }
        for p in 0..PUT_THREADS {
            let (db, acked, pad) = (db.clone(), acked.clone(), pad.clone());
            hs.push(thread::spawn(move || {
                for j in 0..OPS {
                    if db
                        .put(&format!("p{p}-{j:03}"), &format!("{p}-{j}-{pad}"))
                        .is_err()
                    {
                        return;
                    }
                    acked[BATCH_THREADS + p].store(j + 1, SeqCst);
                }
            }));
        }
        let flusher = {
            let (db, done) = (db.clone(), done.clone());
            thread::spawn(move || {
                let mut n = 0;
                while !done.load(SeqCst) {
                    n += 1;
                    let r = if n % 4 == 0 { db.compact() } else { db.flush() };
                    if r.is_err() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            })
        };
        for h in hs {
            h.join().expect("writer panicked");
        }
        done.store(true, SeqCst);
        flusher.join().expect("flusher panicked");
        let crashed = *rig.ctl.dead.read().unwrap();
        let used = rig.ctl.syncs.load(SeqCst) - base;
        drop(db);
        if !crashed {
            rig.mem.crash();
        }
        let acked: Vec<usize> = acked.iter().map(|a| a.load(SeqCst)).collect();

        let db = Rig::on(rig.mem.clone())
            .try_open()
            .unwrap_or_else(|e| panic!("k={k}: reopen failed: {e}"));
        for t in 0..BATCH_THREADS {
            let applied: Vec<bool> = (0..OPS)
                .map(|j| db.get(&format!("b{t}-{j:03}-1")).unwrap().is_some())
                .collect();
            for j in 0..OPS {
                let want = format!("{t}-{j}-{pad}");
                for i in 1..KEYS {
                    let got = db.get(&format!("b{t}-{j:03}-{i}")).unwrap();
                    if applied[j] {
                        assert_eq!(
                            got.as_deref(),
                            Some(want.as_str()),
                            "k={k} t={t} j={j} i={i}: partial batch"
                        );
                    } else {
                        assert!(got.is_none(), "k={k} t={t} j={j} i={i}: partial batch");
                    }
                }
                let key0 = db.get(&format!("b{t}-{j:03}-0")).unwrap();
                let next = j + 1 < OPS && applied[j + 1];
                assert_eq!(
                    key0.is_some(),
                    applied[j] && !next,
                    "k={k} t={t} j={j}: key 0 disagrees with batches {j}/{}",
                    j + 1
                );
                if j > 0 && applied[j] {
                    assert!(
                        applied[j - 1],
                        "k={k} t={t}: batch {j} without batch {}",
                        j - 1
                    );
                }
                if j < acked[t] {
                    assert!(applied[j], "k={k} t={t}: acked batch {j} lost");
                }
            }
            let n_applied = applied.iter().filter(|&&a| a).count();
            let last = db.get(&format!("b{t}-last")).unwrap();
            assert_eq!(
                last,
                n_applied.checked_sub(1).map(|j| j.to_string()),
                "k={k} t={t}: overwrite key disagrees with batches"
            );
        }
        for p in 0..PUT_THREADS {
            for j in 0..acked[BATCH_THREADS + p] {
                assert_eq!(
                    db.get(&format!("p{p}-{j:03}")).unwrap(),
                    Some(format!("{p}-{j}-{pad}")),
                    "k={k}: acked put p{p}-{j} lost"
                );
            }
        }
        (used, crashed)
    };

    let mut k = 1;
    let mut crashes = 0;
    loop {
        let (used, crashed) = run(k, 9000 + k as u64);
        if crashed {
            crashes += 1;
        } else {
            eprintln!("full run used {used} sync points; crashed at {crashes} of them");
            break;
        }
        k += 1;
        assert!(k < 2000, "runs never stop crashing");
    }
    assert!(crashes > 20, "only {crashes} crash points exercised");
}

// ------------------------------------------- batches vs a running flush

// The flush's SSTable fsync is held: the memtable is frozen and a flush is
// mid-write. Batches commit into the fresh memtable meanwhile; readers see
// each batch whole in a scan, with the frozen and the fresh memtable both
// live, and after the flush lands, and after a crash.
#[test]
fn qa_batches_while_a_flush_is_mid_write_stay_whole() {
    let rig = Rig::new(21);
    let db = rig.open();
    for i in 0..50 {
        db.put(&format!("old{i:02}"), "o").unwrap();
    }
    rig.ctl.hold_sst(true);
    let flush = {
        let db = db.clone();
        spawn_timed(move || db.flush())
    };
    rig.ctl.wait_for(&rig.ctl.sst_syncs, 1);
    // batches overwrite frozen keys and add new ones while the flush is held
    for round in 0..20 {
        let mut b = WriteBatch::new();
        for i in 0..50 {
            if i % 5 == 0 {
                b.delete(&format!("old{i:02}"));
            } else {
                b.put(&format!("old{i:02}"), &format!("r{round}"));
            }
        }
        b.put("round", &round.to_string());
        db.write(b).unwrap();
        let view = scan_all(&db);
        let r = view["round"].clone();
        for i in 0..50 {
            let got = view.get(&format!("old{i:02}"));
            if i % 5 == 0 {
                assert!(got.is_none(), "round {round}: delete of a frozen key lost");
            } else {
                assert_eq!(got, Some(&format!("r{r}")), "round {round}: mixed view");
            }
        }
    }
    rig.ctl.hold_sst(false);
    wait(&flush, "flush").unwrap().unwrap();
    let check = |db: &Engine, what: &str| {
        let view = scan_all(db);
        assert_eq!(view["round"], "19", "{what}");
        for i in 0..50 {
            let got = view.get(&format!("old{i:02}"));
            if i % 5 == 0 {
                assert!(got.is_none(), "{what}: old{i:02} came back");
            } else {
                assert_eq!(got.map(String::as_str), Some("r19"), "{what}: old{i:02}");
            }
        }
    };
    check(&db, "after the flush");
    db.flush().unwrap();
    db.compact().unwrap();
    check(&db, "after flush+compact");
    drop(db);
    check(&rig.crash().open(), "after crash");
}

// A leader's single put is mid-fsync. Behind it: a 5 MiB batch that alone
// overfills the 4 MiB memtable, and small puts on both sides of it. All
// succeed, the batch triggers a flush, and everything survives a crash.
#[test]
fn qa_a_batch_that_fills_the_memtable_behind_a_mid_commit_group() {
    let rig = Rig::new(22);
    let db = rig.open();
    let base = rig.wal_syncs();
    rig.ctl.hold_wal(true);
    let lead = {
        let db = db.clone();
        spawn_timed(move || db.put("lead", "v"))
    };
    rig.ctl.wait_for(&rig.ctl.wal_syncs, base + 1);
    let mut rxs = Vec::new();
    {
        let db = db.clone();
        rxs.push(spawn_timed(move || db.put("before", "b")));
    }
    wait_queued(&db, 1);
    {
        let db = db.clone();
        rxs.push(spawn_timed(move || {
            let mib = "m".repeat(1024 * 1024);
            let mut b = WriteBatch::new();
            for i in 0..5 {
                b.put(&format!("fill{i}"), &mib);
            }
            db.write(b)
        }));
    }
    wait_queued(&db, 2);
    {
        let db = db.clone();
        rxs.push(spawn_timed(move || db.put("after", "a")));
    }
    wait_queued(&db, 3);
    rig.ctl.hold_wal(false);
    wait(&lead, "lead").unwrap().unwrap();
    for (i, rx) in rxs.iter().enumerate() {
        wait(rx, "queued")
            .unwrap()
            .unwrap_or_else(|e| panic!("request {i}: {e}"));
    }
    db.wait_for_background(); // the flush runs on its own thread (#16)
    assert!(
        db.sstable_count().unwrap() > 0,
        "the 5 MiB batch never flushed"
    );
    let check = |db: &Engine| {
        for k in ["lead", "before", "after"] {
            assert!(db.get(k).unwrap().is_some(), "{k}");
        }
        for i in 0..5 {
            assert_eq!(
                db.get(&format!("fill{i}")).unwrap().map(|v| v.len()),
                Some(1024 * 1024)
            );
        }
    };
    check(&db);
    drop(db);
    check(&rig.crash().open());
}

// ------------------------------------------------------------- limits

fn batch_with_body(body: usize) -> WriteBatch {
    // 3 x (8 + 5 + 4 MiB) + (8 + 5 + last) == body
    let last = body - 3 * (13 + MIB4) - 13;
    assert!(last <= MIB4);
    let mut b = WriteBatch::new();
    for i in 0..3 {
        b.put(&format!("max{i:02}"), &"z".repeat(MIB4));
    }
    b.put("max03", &"z".repeat(last));
    b
}

#[test]
fn qa_batch_at_exactly_max_body_commits_and_replays() {
    let rig = Rig::new(31);
    let db = rig.open();
    let base = rig.wal_syncs();
    db.write(batch_with_body(MAX_BATCH_BODY)).unwrap();
    // one fsync for the frame, plus one for the fresh segment's header: the
    // 16 MiB batch overfills the memtable and its flush rotates the log
    db.wait_for_background(); // the flush runs on its own thread (#16)
    assert!(
        db.sstable_count().unwrap() > 0,
        "the max batch should flush"
    );
    assert_eq!(
        rig.wal_syncs() - base,
        2,
        "batch frame + rotated segment header"
    );
    db.put("next", "n").unwrap();
    drop(db);
    let db = rig.crash().open();
    assert_eq!(db.get("max00").unwrap().map(|v| v.len()), Some(MIB4));
    let last = MAX_BATCH_BODY - 3 * (13 + MIB4) - 13;
    assert_eq!(db.get("max03").unwrap().map(|v| v.len()), Some(last));
    assert_eq!(db.get("next").unwrap().as_deref(), Some("n"));
}

#[test]
fn qa_batch_one_byte_over_max_body_is_invalid_and_writes_nothing() {
    let rig = Rig::new(32);
    let db = rig.open();
    db.put("pre", "p").unwrap();
    let base = rig.wal_syncs();
    let wal_before = rig.mem.read_all(&seg(0)).unwrap();
    let err = db.write(batch_with_body(MAX_BATCH_BODY + 1)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(rig.wal_syncs(), base, "an invalid batch reached an fsync");
    assert_eq!(
        rig.mem.read_all(&seg(0)).unwrap(),
        wal_before,
        "log changed"
    );
    assert_eq!(db.get("max00").unwrap(), None);
    assert_eq!(db.queued_requests(), 0);
    db.put("post", "p").unwrap();
    drop(db);
    let db = rig.restart().open();
    assert_eq!(db.get("max00").unwrap(), None);
    assert_eq!(db.get("post").unwrap().as_deref(), Some("p"));
}

// An oversized key anywhere in the batch (including on a delete) fails it
// whole, up front, while the valid entries before it are never applied.
#[test]
fn qa_oversized_key_on_a_delete_fails_the_whole_batch() {
    let rig = Rig::new(33);
    let db = rig.open();
    db.put("a", "old").unwrap();
    let base = rig.wal_syncs();
    let mut b = WriteBatch::new();
    b.put("a", "new")
        .put("b", "x")
        .delete(&"k".repeat(64 * 1024 + 1));
    assert_eq!(db.write(b).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    let mut b = WriteBatch::new();
    b.delete("a").put(&"k".repeat(64 * 1024 + 1), "v");
    assert_eq!(db.write(b).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert_eq!(rig.wal_syncs(), base);
    assert_eq!(db.get("a").unwrap().as_deref(), Some("old"));
    assert_eq!(db.get("b").unwrap(), None);
    // limits are inclusive: a 64 KiB key and a 4 MiB value are fine
    let mut b = WriteBatch::new();
    b.put(&"k".repeat(64 * 1024), &"v".repeat(MIB4))
        .delete(&"d".repeat(64 * 1024));
    db.write(b).unwrap();
}

// Entry-count caps: a 600-entry batch exceeds the 512-entry group cap alone
// and still commits as one frame with one fsync; a 511-entry batch and one
// put fit in one group (512 entries, one fsync); a 512-entry batch and one
// put don't (two fsyncs).
#[test]
fn qa_entry_count_caps_group_whole_batches() {
    let tiny = |n: usize, tag: &str| {
        let mut b = WriteBatch::new();
        for i in 0..n {
            b.put(&format!("{tag}{i:04}"), "");
        }
        b
    };
    // alone
    let rig = Rig::new(34);
    let db = rig.open();
    let base = rig.wal_syncs();
    db.write(tiny(600, "solo")).unwrap();
    assert_eq!(rig.wal_syncs() - base, 1);
    assert_eq!(db.scan_prefix("solo").unwrap().iter().unwrap().count(), 600);

    for (n, want_groups) in [(511usize, 1usize), (512, 2), (600, 2)] {
        let rig = Rig::new(35 + n as u64);
        let db = rig.open();
        let base = rig.wal_syncs();
        rig.ctl.hold_wal(true);
        let lead = {
            let db = db.clone();
            spawn_timed(move || db.put("lead", "v"))
        };
        rig.ctl.wait_for(&rig.ctl.wal_syncs, base + 1);
        let small = {
            let db = db.clone();
            spawn_timed(move || db.put("small", "s"))
        };
        wait_queued(&db, 1);
        let big = {
            let db = db.clone();
            let b = tiny(n, "t");
            spawn_timed(move || db.write(b))
        };
        wait_queued(&db, 2);
        rig.ctl.hold_wal(false);
        wait(&lead, "lead").unwrap().unwrap();
        wait(&small, "small").unwrap().unwrap();
        wait(&big, "big").unwrap().unwrap();
        assert_eq!(
            rig.wal_syncs() - base - 1,
            want_groups,
            "put + {n}-entry batch queued together"
        );
        assert_eq!(db.scan_prefix("t").unwrap().iter().unwrap().count(), n);
        drop(db);
        let db = rig.crash().open();
        assert_eq!(db.scan_prefix("t").unwrap().iter().unwrap().count(), n);
        assert!(db.get("small").unwrap().is_some());
    }
}

// ------------------------------------------------ ordering and shadowing

// Keys pushed down to L1 by compaction, then a batch deletes some, deletes
// and re-puts others, puts then deletes others. Correct in memory, after a
// flush, after compaction again (tombstones must not drop too early), and
// after a crash.
#[test]
fn qa_batch_deletes_shadow_keys_in_deeper_levels() {
    let rig = Rig::new(41);
    let db = rig.open();
    for round in 0..5 {
        for i in 0..40 {
            db.put(&format!("k{i:02}"), &format!("v{round}")).unwrap();
        }
        db.flush().unwrap();
    }
    db.compact().unwrap();
    db.wait_for_background(); // the flush runs on its own thread (#16)
    assert!(db.sstable_count().unwrap() > 0);
    let mut b = WriteBatch::new();
    for i in 0..40 {
        match i % 4 {
            0 => b.delete(&format!("k{i:02}")),
            1 => b
                .delete(&format!("k{i:02}"))
                .put(&format!("k{i:02}"), "back"),
            2 => b
                .put(&format!("k{i:02}"), "gone")
                .delete(&format!("k{i:02}")),
            _ => &mut b,
        };
    }
    db.write(b).unwrap();
    let check = |db: &Engine, what: &str| {
        let view = scan_all(db);
        for i in 0..40 {
            let got = view.get(&format!("k{i:02}")).map(String::as_str);
            let want = match i % 4 {
                0 | 2 => None,
                1 => Some("back"),
                _ => Some("v4"),
            };
            assert_eq!(got, want, "{what}: k{i:02}");
            assert_eq!(
                db.get(&format!("k{i:02}")).unwrap().as_deref(),
                want,
                "{what}: get k{i:02}"
            );
        }
    };
    check(&db, "memtable");
    db.flush().unwrap();
    check(&db, "after flush");
    db.compact().unwrap();
    check(&db, "after compact");
    drop(db);
    let db = rig.crash().open();
    check(&db, "after crash");
}

// The same key written by many concurrent batches: groups merge batches
// from different threads into one frame, and the final value must be the
// last batch in commit order, the same in memory and after replay.
#[test]
fn qa_many_writers_same_keys_replay_matches_memory() {
    let rig = Rig::new(42);
    let db = rig.open();
    let hs: Vec<_> = (0..8)
        .map(|t| {
            let db = db.clone();
            thread::spawn(move || {
                for j in 0..200 {
                    let v = format!("{t}:{j}");
                    let mut b = WriteBatch::new();
                    b.put("x", &v).put("y", &v).delete("z").put("z", &v);
                    if j % 7 == 0 {
                        b.delete("y").put("y", &v);
                    }
                    db.write(b).unwrap();
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let before = scan_all(&db);
    assert_eq!(before["x"], before["y"]);
    assert_eq!(before["x"], before["z"]);
    drop(db);
    let after = scan_all(&rig.crash().open());
    assert_eq!(before, after, "replay disagrees with memory");
}

// ---------------------------------------------- readers and consistency

// M writers batch-write a pair of keys and a per-writer counter while a
// flusher runs; readers' single-scan views must always have x == y (one
// batch, never two halves) and never see a counter go backwards.
#[test]
fn qa_readers_never_see_mixed_batches_from_concurrent_writers() {
    let rig = Rig::new(51);
    let db = rig.open();
    let stop = Arc::new(AtomicBool::new(false));
    let pad = "w".repeat(2048);
    let writers: Vec<_> = (0..4)
        .map(|t| {
            let (db, pad) = (db.clone(), pad.clone());
            thread::spawn(move || {
                for j in 1..=600u32 {
                    let v = format!("{t}:{j:05}:{pad}");
                    let mut b = WriteBatch::new();
                    b.put("pair:x", &v)
                        .put(&format!("ctr:{t}"), &format!("{j:05}"))
                        .put("pair:y", &v);
                    db.write(b).unwrap();
                }
            })
        })
        .collect();
    let flusher = {
        let (db, stop) = (db.clone(), stop.clone());
        thread::spawn(move || {
            let mut n = 0;
            while !stop.load(SeqCst) {
                n += 1;
                if n % 10 == 0 {
                    db.compact().unwrap();
                } else {
                    db.flush().unwrap();
                }
                thread::sleep(Duration::from_millis(1));
            }
        })
    };
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let (db, stop) = (db.clone(), stop.clone());
            thread::spawn(move || {
                let mut last = [0u32; 4];
                let mut views = 0u64;
                while !stop.load(SeqCst) {
                    let view = scan_all(&db);
                    assert_eq!(
                        view.get("pair:x"),
                        view.get("pair:y"),
                        "x and y from different batches"
                    );
                    for (t, l) in last.iter_mut().enumerate() {
                        let c = view
                            .get(&format!("ctr:{t}"))
                            .map_or(0, |s| s.parse::<u32>().unwrap());
                        assert!(c >= *l, "ctr:{t} went back from {l} to {c}");
                        *l = c;
                    }
                    views += 1;
                }
                views
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, SeqCst);
    flusher.join().unwrap();
    for r in readers {
        assert!(r.join().unwrap() > 0);
    }
}

// A scan guard held while writers queue many batches: the view is fixed
// (iterating twice gives the same rows, every batch whole), no batch commits
// under it, and once dropped every queued batch commits.
#[test]
fn qa_scan_held_across_batch_commits_is_one_view() {
    let rig = Rig::new(52);
    let db = rig.open();
    for j in 0..10 {
        db.put_batch(&[(&format!("s{j:03}-a"), "v"), (&format!("s{j:03}-b"), "v")])
            .unwrap();
    }
    let scan = db.scan().unwrap();
    let first: Vec<_> = scan.iter().unwrap().map(Result::unwrap).collect();
    let writer = {
        let db = db.clone();
        spawn_timed(move || {
            for j in 10..60 {
                db.put_batch(&[(&format!("s{j:03}-a"), "v"), (&format!("s{j:03}-b"), "v")])?;
            }
            Ok::<_, io::Error>(())
        })
    };
    thread::sleep(Duration::from_millis(50));
    let second: Vec<_> = scan.iter().unwrap().map(Result::unwrap).collect();
    assert_eq!(first, second, "a held view changed");
    assert_eq!(first.len(), 20);
    drop(scan);
    wait(&writer, "writer behind the scan").unwrap().unwrap();
    assert_eq!(scan_all(&db).len(), 120);
}

// --------------------------------------------- failures: stall and panic

// A flush fails (SSTable fsync), the next memtable fills, and writes stall.
// A batch arriving then is refused as a whole with a non-InvalidInput error,
// nothing of it is visible, and it is absent even after a clean restart
// (it never reached the log). Once the fault clears, flush() resumes writes.
#[test]
fn qa_stalled_engine_refuses_a_whole_batch() {
    let rig = Rig::new(61);
    let db = rig.open();
    rig.ctl.fail_sst.store(true, SeqCst);
    let mib = "s".repeat(1024 * 1024);
    // fill the first memtable: its flush fails and it stays frozen
    let mut b = WriteBatch::new();
    for i in 0..5 {
        b.put(&format!("first{i}"), &mib);
    }
    db.write(b).unwrap();
    db.wait_for_background(); // the flush runs on its own thread (#16)
    assert_eq!(
        db.sstable_count().unwrap(),
        0,
        "the flush should have failed"
    );
    // fill the second: accepted (it isn't full until this lands)
    let mut b = WriteBatch::new();
    for i in 0..5 {
        b.put(&format!("second{i}"), &mib);
    }
    db.write(b).unwrap();
    // now stalled
    let syncs = rig.wal_syncs();
    let mut b = WriteBatch::new();
    for i in 0..20 {
        b.put(&format!("refused{i:02}"), "r");
    }
    b.delete("first0");
    let err = db.write(b).unwrap_err();
    assert_ne!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
    assert_eq!(rig.wal_syncs(), syncs, "a refused batch reached the log");
    let visible = (0..20)
        .filter(|i| db.get(&format!("refused{i:02}")).unwrap().is_some())
        .count();
    assert_eq!(visible, 0, "refused batch partly visible");
    assert!(
        db.get("first0").unwrap().is_some(),
        "refused delete applied"
    );
    // a single put is refused the same way
    assert!(db.put("single", "x").is_err());

    rig.ctl.fail_sst.store(false, SeqCst);
    db.flush().unwrap();
    db.put_batch(&[("resumed", "1"), ("resumed2", "2")])
        .unwrap();
    drop(db);
    let db = rig.restart().open();
    for i in 0..20 {
        assert!(db.get(&format!("refused{i:02}")).unwrap().is_none());
    }
    for i in 0..5 {
        assert!(db.get(&format!("first{i}")).unwrap().is_some());
        assert!(db.get(&format!("second{i}")).unwrap().is_some());
    }
    assert_eq!(db.get("resumed2").unwrap().as_deref(), Some("2"));
}

// Contract: "InvalidInput means nothing was written". A WAL fsync that fails
// with EINVAL (Rust maps it to InvalidInput; Linux returns it from fsync on
// files that don't support sync) happens after the frame is appended, and the
// engine passes the kind through. The caller sees InvalidInput, may treat it
// as "not written" and skip the retry, yet the batch comes back on restart.
#[test]
fn qa_invalid_input_from_a_failed_fsync_still_means_nothing_written() {
    let rig = Rig::new(72);
    let db = rig.open();
    let base = rig.wal_syncs();
    rig.ctl.einval_wal_at.store(base + 1, SeqCst);
    let err = db.put_batch(&[("e1", "v"), ("e2", "v")]).unwrap_err();
    drop(db);
    let db = rig.restart().open();
    let present = db.get("e1").unwrap().is_some();
    assert!(
        !(err.kind() == io::ErrorKind::InvalidInput && present),
        "write returned InvalidInput ({err}) but the batch is present after restart"
    );
}

// The leader panics inside the fsync of a group holding a batch and a put.
// Nobody hangs, the non-leader gets an error, later writes fail fast (no
// hang), and after a clean restart or a crash the batch is whole or absent.
#[test]
fn qa_leader_panic_with_a_batch_in_its_group() {
    for power_cut in [false, true] {
        let rig = Rig::new(71);
        let db = rig.open();
        db.put("before", "ok").unwrap();
        let base = rig.wal_syncs();
        rig.ctl.hold_wal(true);
        let lead = {
            let db = db.clone();
            spawn_timed(move || db.put("lead", "v"))
        };
        rig.ctl.wait_for(&rig.ctl.wal_syncs, base + 1);
        rig.ctl.panic_wal_at.store(base + 2, SeqCst);
        let keys: Vec<String> = (0..30).map(|i| format!("pb{i:02}")).collect();
        let batch = {
            let db = db.clone();
            let mut b = WriteBatch::new();
            for k in &keys {
                b.put(k, "v");
            }
            spawn_timed(move || db.write(b))
        };
        wait_queued(&db, 1);
        let put = {
            let db = db.clone();
            spawn_timed(move || db.put("neighbour", "n"))
        };
        wait_queued(&db, 2);
        rig.ctl.hold_wal(false);
        wait(&lead, "lead").unwrap().unwrap();
        let rb = wait(&batch, "batch");
        let rp = wait(&put, "neighbour");
        let panicked = [rb.is_err(), rp.is_err()].iter().filter(|&&p| p).count();
        assert_eq!(panicked, 1, "exactly the leader panics: {rb:?} {rp:?}");
        if let Ok(r) = &rb {
            assert!(r.is_err(), "batch acked in a panicked group");
        }
        if let Ok(r) = &rp {
            assert!(r.is_err(), "put acked in a panicked group");
        }
        // later writes return (Err), never hang
        let later = {
            let db = db.clone();
            spawn_timed(move || db.put_batch(&[("later", "x")]))
        };
        let _ = wait(&later, "write after leader panic");
        drop(db);
        let rig = if power_cut {
            rig.crash()
        } else {
            rig.restart()
        };
        let db = rig.open();
        assert_eq!(db.get("before").unwrap().as_deref(), Some("ok"));
        let present = keys.iter().filter(|k| db.get(k).unwrap().is_some()).count();
        assert!(
            present == 0 || present == keys.len(),
            "power_cut={power_cut}: {present} of {} batch keys",
            keys.len()
        );
        if power_cut {
            assert_eq!(present, 0, "unsynced batch survived power loss");
        }
        db.put("works", "y").unwrap();
    }
}

// ---------------------------------------------- damaged multi-batch WAL

fn crc_update(crc: u32, bytes: &[u8]) -> u32 {
    bytes.iter().fold(crc, |crc, &b| {
        (0..8).fold(crc ^ b as u32, |c, _| {
            (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())
        })
    })
}

fn salted(salt: u32, bytes: &[u8]) -> u32 {
    !crc_update(crc_update(!0, &salt.to_le_bytes()), bytes)
}

// frame end offsets of a v2 segment; panics on any byte outside a valid frame
fn parse_v2(bytes: &[u8]) -> Vec<usize> {
    assert_eq!(&bytes[..8], b"YDBWAL02");
    let salt = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let mut pos = 16;
    let mut ends = Vec::new();
    while pos < bytes.len() {
        let h = &bytes[pos..pos + 16];
        let u = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
        assert_eq!(salted(salt, &h[4..]), u(0), "bad head at {pos}");
        let body_len = u(8) as usize;
        let body = &bytes[pos + 16..pos + 16 + body_len];
        assert_eq!(salted(salt, body), u(12), "bad body at {pos}");
        pos += 16 + body_len;
        ends.push(pos);
    }
    assert_eq!(pos, bytes.len());
    ends
}

fn clone_disk(mem: &MemEnv, seed: u64) -> Arc<MemEnv> {
    let fresh = Arc::new(MemEnv::new(seed));
    for (path, bytes) in mem.image() {
        fresh.create_dir_all(path.parent().unwrap()).unwrap();
        fresh.write_all(&path, &bytes).unwrap();
    }
    fresh
}

type Ops = Vec<(String, Option<String>)>;

// what the engine writes, one Ops per request (one frame each, written
// sequentially by one thread)
fn wal_workload() -> Vec<Ops> {
    let kv = |k: &str, v: &str| (k.to_string(), Some(v.to_string()));
    let del = |k: &str| (k.to_string(), None);
    vec![
        vec![kv("solo1", "a")],
        (0..5)
            .map(|i| kv(&format!("b1-{i}"), &format!("v{i}")))
            .collect(),
        vec![kv("solo2", "b")],
        vec![
            kv("b1-0", "x"),
            del("b1-0"),
            kv("b1-0", "y"),
            del("solo1"),
            kv("b3", ""),
        ],
        vec![del("solo2")],
        (0..10)
            .map(|i| kv(&format!("b5-{i:02}"), &"long".repeat(i + 1)))
            .collect(),
        vec![kv("", "empty-key"), del("b1-4"), kv("b1-4", "again")],
        vec![kv("solo3", "c")],
    ]
}

fn model_of(ops: &[Ops]) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for o in ops {
        for (k, v) in o {
            match v {
                Some(v) => m.insert(k.clone(), v.clone()),
                None => m.remove(k),
            };
        }
    }
    m
}

fn engine_written_wal(seed: u64) -> (Arc<MemEnv>, Vec<u8>, Vec<usize>, Vec<Ops>) {
    let rig = Rig::new(seed);
    let db = rig.open();
    let ops = wal_workload();
    for o in &ops {
        if o.len() == 1 {
            match &o[0].1 {
                Some(v) => db.put(&o[0].0, v).unwrap(),
                None => db.delete(&o[0].0).unwrap(),
            }
        } else {
            db.write(batch_of(o)).unwrap();
        }
    }
    assert_eq!(scan_all(&db), model_of(&ops), "live state");
    drop(db);
    let bytes = rig.mem.read_all(&seg(0)).unwrap();
    let ends = parse_v2(&bytes);
    assert_eq!(ends.len(), ops.len(), "one frame per request");
    (rig.mem.clone(), bytes, ends, ops)
}

// Every prefix of a log of batch frames and single writes replays exactly
// the whole frames in it, never part of one.
#[test]
fn qa_every_prefix_of_a_multi_batch_wal_replays_whole_frames() {
    let (mem, bytes, ends, ops) = engine_written_wal(81);
    for cut in 16..=bytes.len() {
        let disk = clone_disk(&mem, 2000 + cut as u64);
        disk.write_all(&seg(0), &bytes[..cut]).unwrap();
        let db = Rig::on(disk)
            .try_open()
            .unwrap_or_else(|e| panic!("cut {cut}: {e}"));
        let whole = ends.iter().filter(|&&e| e <= cut).count();
        assert_eq!(scan_all(&db), model_of(&ops[..whole]), "cut {cut}");
    }
}

// Every single-byte flip: the db either refuses to open (file untouched) or
// opens with all frames but the damaged last one. Never part of a batch.
#[test]
fn qa_every_byte_flip_of_a_multi_batch_wal_is_all_or_refused() {
    let (mem, bytes, ends, ops) = engine_written_wal(82);
    let last_start = ends[ends.len() - 2];
    let all_but_last = model_of(&ops[..ops.len() - 1]);
    let (mut opened, mut refused) = (0, 0);
    for p in 16..bytes.len() {
        for mask in [0x01u8, 0xFF] {
            let disk = clone_disk(&mem, 5000 + p as u64);
            let mut bad = bytes.clone();
            bad[p] ^= mask;
            disk.write_all(&seg(0), &bad).unwrap();
            match Rig::on(disk.clone()).try_open() {
                Ok(db) => {
                    opened += 1;
                    assert!(
                        p >= last_start,
                        "flip {mask:#x} at {p} before the last frame opened"
                    );
                    assert_eq!(scan_all(&db), all_but_last, "flip {mask:#x} at {p}");
                }
                Err(_) => {
                    refused += 1;
                    assert_eq!(disk.read_all(&seg(0)).unwrap(), bad, "flip at {p}: touched");
                }
            }
        }
    }
    eprintln!("{opened} opened, {refused} refused");
    assert_eq!(
        opened,
        2 * (bytes.len() - last_start),
        "every flip in the last frame opens"
    );
}

// The most entries a legal batch can hold: 2^21 empty-key deletes is a body
// of exactly 16 MiB (8 bytes each). One frame, one fsync, replays whole.
#[test]
fn qa_max_entry_count_batch_commits_and_replays() {
    let rig = Rig::new(91);
    let db = rig.open();
    db.put("", "before").unwrap();
    let mut b = WriteBatch::new();
    for _ in 0..MAX_BATCH_BODY / 8 - 1 {
        b.delete("");
    }
    b.put("", "z"); // 8 + 1 bytes: now one byte over
    let err = db.write(b).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(db.get("").unwrap().as_deref(), Some("before"));

    let mut b = WriteBatch::new();
    for _ in 0..MAX_BATCH_BODY / 8 {
        b.delete("");
    }
    assert_eq!(b.len(), 1 << 21);
    let base = rig.wal_syncs();
    db.write(b).unwrap();
    assert_eq!(rig.wal_syncs() - base, 1);
    assert_eq!(db.get("").unwrap(), None);
    db.put("after", "a").unwrap();
    drop(db);
    let db = rig.crash().open();
    assert_eq!(db.get("").unwrap(), None);
    assert_eq!(db.get("after").unwrap().as_deref(), Some("a"));
}
