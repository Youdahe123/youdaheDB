#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! QA for #17 (background compaction with rate limiting): adversarial tests.
//!
//! Self-contained: `QaEnv` wraps MemEnv and can hold or panic a table read,
//! hold one table fsync, fail a MANIFEST fsync, or crash at a named point
//! (the flush re-id rename, a table fsync, a MANIFEST fsync, an input unlink).
//! Every wait has a deadline and every hold is released before asserting, so
//! a broken build fails instead of hanging.

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use youdaheDB::env::{Env, EnvFile, EnvLock, EnvRef, EnvThread, MemEnv, ThreadBody};
use youdaheDB::log::Logger;
use youdaheDB::{Engine, WriteBatch};

const DIR: &str = "/db";
// 64 KiB values: a 4 MiB memtable holds about 64 of them
const VALUE: usize = 64 * 1024;
const FILL: usize = 64;
const L0_TRIGGER: usize = 4;
const L0_STOP: usize = 12;

// ---------------------------------------------------------------- the env

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Point {
    // the flush re-id rename (sst-X.sst -> sst-Y.sst): crash instead of it
    ReidRenameBefore,
    // ... crash right after it, before the directory sync
    ReidRenameAfter,
    // ... crash after the directory sync that follows it, before the append
    ReidRenameSynced,
    // the next table fsync (a merge output mid-write)
    TableSync,
    // the next MANIFEST fsync, before it lands
    ManifestSync,
    // the next MANIFEST fsync, right after it lands
    ManifestSynced,
    // the next unlink of a live-named table (a committed compaction's input)
    TableRemove,
}

struct Gate {
    on: Mutex<bool>,
    cv: Condvar,
    entered: AtomicUsize,
}

impl Gate {
    fn new() -> Self {
        Gate {
            on: Mutex::new(false),
            cv: Condvar::new(),
            entered: AtomicUsize::new(0),
        }
    }
    fn set(&self, on: bool) {
        *self.on.lock().unwrap() = on;
        self.cv.notify_all();
    }
    fn pass(&self) {
        self.entered.fetch_add(1, SeqCst);
        self.cv.notify_all();
        let mut on = self.on.lock().unwrap();
        while *on {
            on = self.cv.wait(on).unwrap();
        }
    }
    // waits (bounded) until `n` threads entered the gate
    fn wait_entered(&self, n: usize, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while self.entered.load(SeqCst) < n {
            if Instant::now() > end {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        true
    }
}

struct Ctl {
    mem: Arc<MemEnv>,
    // every open of a table for reading passes this gate
    read: Gate,
    read_panic_once: AtomicBool,
    read_fail: AtomicBool,
    // the next table fsync, once armed, waits on this gate
    sync: Gate,
    sync_hold_once: AtomicBool,
    manifest_fail_once: AtomicBool,
    point: Mutex<Option<Point>>,
    reid_renamed: AtomicBool,
    crashed: AtomicBool,
    reid_renames: AtomicUsize,
}

impl Ctl {
    fn arm(&self, p: Point) {
        *self.point.lock().unwrap() = Some(p);
    }
    fn take_if(&self, p: Point) -> bool {
        let mut g = self.point.lock().unwrap();
        if *g == Some(p) {
            *g = None;
            true
        } else {
            false
        }
    }
    fn crash(&self) -> io::Error {
        self.mem.crash();
        self.crashed.store(true, SeqCst);
        io::Error::other("qa: simulated crash")
    }
    fn wait_crashed(&self, secs: u64) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        while !self.crashed.load(SeqCst) {
            if Instant::now() > end {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        true
    }
    fn on_sync(&self, path: &Path) -> io::Result<()> {
        let name = file_name(path);
        if name.starts_with("sst-") {
            if self.sync_hold_once.swap(false, SeqCst) {
                self.sync.pass();
            }
            if self.take_if(Point::TableSync) {
                return Err(self.crash());
            }
        }
        if name == "MANIFEST" {
            if self.take_if(Point::ManifestSync) {
                return Err(self.crash());
            }
            if self.manifest_fail_once.swap(false, SeqCst) {
                return Err(io::Error::other("qa: injected MANIFEST fsync failure"));
            }
        }
        Ok(())
    }
    fn after_sync(&self, path: &Path) -> io::Result<()> {
        if file_name(path) == "MANIFEST" && self.take_if(Point::ManifestSynced) {
            return Err(self.crash());
        }
        Ok(())
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string()
}

fn is_live_sst(path: &Path) -> bool {
    let n = file_name(path);
    n.starts_with("sst-") && n.ends_with(".sst")
}

struct QaFile {
    inner: Box<dyn EnvFile>,
    path: PathBuf,
    ctl: Arc<Ctl>,
}

impl Read for QaFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}
impl Write for QaFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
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
        self.ctl.on_sync(&self.path)?;
        self.inner.sync_all()?;
        self.ctl.after_sync(&self.path)
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
}

struct QaEnv {
    ctl: Arc<Ctl>,
}

impl QaEnv {
    fn wrap(&self, path: &Path, f: io::Result<Box<dyn EnvFile>>) -> io::Result<Box<dyn EnvFile>> {
        Ok(Box::new(QaFile {
            inner: f?,
            path: path.to_path_buf(),
            ctl: self.ctl.clone(),
        }))
    }
}

impl Env for QaEnv {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        if file_name(path).starts_with("sst-") {
            self.ctl.read.pass();
            if self.ctl.read_panic_once.swap(false, SeqCst) {
                panic!("qa: injected panic opening a table");
            }
            if self.ctl.read_fail.load(SeqCst) {
                return Err(io::Error::other("qa: injected table read failure"));
            }
        }
        self.wrap(path, self.ctl.mem.open_read(path))
    }
    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.wrap(path, self.ctl.mem.open_rw(path))
    }
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.wrap(path, self.ctl.mem.open_append(path))
    }
    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.wrap(path, self.ctl.mem.create_truncate(path))
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let reid = is_live_sst(from) && is_live_sst(to);
        if reid {
            self.ctl.reid_renames.fetch_add(1, SeqCst);
            if self.ctl.take_if(Point::ReidRenameBefore) {
                return Err(self.ctl.crash());
            }
        }
        self.ctl.mem.rename(from, to)?;
        if reid {
            if self.ctl.take_if(Point::ReidRenameAfter) {
                return Err(self.ctl.crash());
            }
            if *self.ctl.point.lock().unwrap() == Some(Point::ReidRenameSynced) {
                self.ctl.reid_renamed.store(true, SeqCst);
            }
        }
        Ok(())
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        if is_live_sst(path) && self.ctl.take_if(Point::TableRemove) {
            return Err(self.ctl.crash());
        }
        self.ctl.mem.remove_file(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.ctl.mem.read_dir(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.ctl.mem.create_dir_all(path)
    }
    fn exists(&self, path: &Path) -> bool {
        self.ctl.mem.exists(path)
    }
    fn is_plain_file(&self, path: &Path) -> io::Result<bool> {
        self.ctl.mem.is_plain_file(path)
    }
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.ctl.mem.real_path(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.ctl.mem.sync_dir(path)?;
        if self.ctl.reid_renamed.swap(false, SeqCst) && self.ctl.take_if(Point::ReidRenameSynced) {
            return Err(self.ctl.crash());
        }
        Ok(())
    }
    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.ctl.mem.lock_file(path)
    }
    fn now(&self) -> Duration {
        self.ctl.mem.now()
    }

    fn logger(&self) -> &Logger {
        self.ctl.mem.logger()
    }
    fn next_u64(&self) -> u64 {
        self.ctl.mem.next_u64()
    }
    fn spawn(&self, name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
        self.ctl.mem.spawn(name, body)
    }
    fn sleep(&self, d: Duration) {
        self.ctl.mem.sleep(d)
    }
    fn listen(
        &self,
        addr: std::net::SocketAddr,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvListener>> {
        self.ctl.mem.listen(addr)
    }
    fn connect(
        &self,
        addr: std::net::SocketAddr,
        timeout: Duration,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvStream>> {
        self.ctl.mem.connect(addr, timeout)
    }
    fn fill_secure_random(&self, buf: &mut [u8]) -> std::io::Result<()> {
        self.ctl.mem.fill_secure_random(buf)
    }
    fn create_private(
        &self,
        path: &std::path::Path,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvFile>> {
        self.ctl.mem.create_private(path)
    }
    fn is_private(&self, path: &std::path::Path) -> std::io::Result<bool> {
        self.ctl.mem.is_private(path)
    }
}

struct Rig {
    ctl: Arc<Ctl>,
    env: EnvRef,
}

impl Rig {
    fn new(seed: u64) -> Self {
        let ctl = Arc::new(Ctl {
            mem: Arc::new(MemEnv::new(seed)),
            read: Gate::new(),
            read_panic_once: AtomicBool::new(false),
            read_fail: AtomicBool::new(false),
            sync: Gate::new(),
            sync_hold_once: AtomicBool::new(false),
            manifest_fail_once: AtomicBool::new(false),
            point: Mutex::new(None),
            reid_renamed: AtomicBool::new(false),
            crashed: AtomicBool::new(false),
            reid_renames: AtomicUsize::new(0),
        });
        let env: EnvRef = Arc::new(QaEnv { ctl: ctl.clone() });
        Rig { ctl, env }
    }
    fn open(&self) -> Engine {
        Engine::open_with_env(&self.env, DIR).expect("open")
    }
    // releases every hold and disarms every trigger
    fn release_all(&self) {
        *self.ctl.point.lock().unwrap() = None;
        self.ctl.sync_hold_once.store(false, SeqCst);
        self.ctl.read_panic_once.store(false, SeqCst);
        self.ctl.read_fail.store(false, SeqCst);
        self.ctl.manifest_fail_once.store(false, SeqCst);
        self.ctl.read.set(false);
        self.ctl.sync.set(false);
    }
    fn files(&self) -> Vec<String> {
        self.ctl
            .mem
            .read_dir(Path::new(DIR))
            .unwrap()
            .iter()
            .map(|p| file_name(p))
            .collect()
    }
    fn sst_files(&self) -> usize {
        self.files()
            .iter()
            .filter(|n| n.starts_with("sst-") && n.ends_with(".sst"))
            .count()
    }
    // no table file the engine doesn't list, no temp file
    fn assert_no_strays(&self, db: &Engine, what: &str) {
        let files = self.files();
        let tmp: Vec<_> = files
            .iter()
            .filter(|n| n.starts_with("sst-") && n.ends_with(".tmp"))
            .collect();
        assert!(tmp.is_empty(), "{what}: temp tables left: {tmp:?}");
        assert_eq!(
            self.sst_files(),
            db.sstable_count().unwrap(),
            "{what}: table files on disk vs live tables: {files:?}"
        );
    }
}

// ---------------------------------------------------------------- helpers

type Model = BTreeMap<String, Option<String>>;

fn val(key: &str, ver: u64, size: usize) -> String {
    let head = format!("{key}|{ver:010}|");
    let pad = size.saturating_sub(head.len());
    format!("{head}{}", "x".repeat(pad))
}

fn ver_of(v: &str) -> u64 {
    v.split('|').nth(1).unwrap().parse().unwrap()
}

fn within<T: Send + 'static>(secs: u64, what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(v) => v,
        Err(_) => panic!("{what} did not finish within {secs}s"),
    }
}

fn check_model(db: &Engine, model: &Model, what: &str) {
    for (k, v) in model {
        let got = db.get(k).unwrap_or_else(|e| panic!("{what}: get {k}: {e}"));
        assert_eq!(
            got.as_ref().map(|s| &s[..s.len().min(40)]),
            v.as_ref().map(|s| &s[..s.len().min(40)]),
            "{what}: key {k}"
        );
        assert_eq!(got.as_ref().map(String::len), v.as_ref().map(String::len));
    }
    // and a scan returns exactly the live part of the model, in order
    let scan = db.scan().unwrap();
    let rows: Vec<(String, String)> = scan
        .iter()
        .unwrap()
        .map(|e| e.unwrap_or_else(|e| panic!("{what}: scan: {e}")))
        .collect();
    drop(scan);
    let want: Vec<(String, String)> = model
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|v| (k.clone(), v.clone())))
        .collect();
    assert_eq!(rows.len(), want.len(), "{what}: scan row count");
    for (a, b) in rows.iter().zip(&want) {
        assert_eq!(a.0, b.0, "{what}: scan keys");
        assert!(a.1 == b.1, "{what}: scan value of {}", a.0);
    }
}

fn put(db: &Engine, model: &mut Model, k: &str, v: String) {
    db.put(k, &v).unwrap();
    model.insert(k.to_string(), Some(v));
}

// `n` 64 KiB puts over `keys` keys starting at version `ver`
fn fill(db: &Engine, model: &mut Model, n: usize, keys: usize, ver: &mut u64) {
    // 7 is coprime with every `keys` used, so the first `keys` puts are distinct
    let base = *ver as usize;
    for i in 0..n {
        let k = format!("k{:04}", (base + i * 7) % keys);
        *ver += 1;
        put(db, model, &k, val(&k, *ver, VALUE));
    }
}

// L0 tables made with flush(): `tables` of them, each about half a memtable,
// with overlapping keys and a few deletes
fn make_l0(db: &Engine, model: &mut Model, tables: usize, ver: &mut u64) {
    for _ in 0..tables {
        fill(db, model, FILL / 2, 80, ver);
        let k = format!("k{:04}", *ver % 80);
        db.delete(&k).unwrap();
        model.insert(k, None);
        db.flush().unwrap();
    }
}

// reopens after a crash, lets the reopened engine's compaction run, and
// checks the model and stray files (twice: right after open, and after
// background work and a second reopen)
fn reopen_and_check(rig: &Rig, model: &Model, what: &str) {
    rig.release_all();
    let db = rig.open();
    check_model(&db, model, &format!("{what}: after reopen"));
    within(60, "wait_for_background after reopen", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    check_model(&db, model, &format!("{what}: after background work"));
    rig.assert_no_strays(&db, what);
    drop(db);
    let db = rig.open();
    within(60, "wait_for_background after 2nd reopen", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    check_model(&db, model, &format!("{what}: after 2nd reopen"));
    rig.assert_no_strays(&db, &format!("{what}: 2nd reopen"));
}

fn drop_within(db: Engine, secs: u64, what: &str) {
    within(secs, what, move || drop(db));
}

// ---------------------------------------------------------------- B1: flush re-id

// Sets up B1 deterministically: a background flush takes its id and is held
// at its table fsync; a manual compact() then reserves and commits ids past
// it, moving the manifest's `next` past the flush's id. Returns once the
// compaction committed, with the flush still held.
fn flush_behind_a_compaction(rig: &Rig, db: &Engine, model: &mut Model, ver: &mut u64) {
    make_l0(db, model, 2, ver);
    rig.ctl.sync.set(true);
    rig.ctl.sync_hold_once.store(true, SeqCst);
    // fill the memtable: the background flush starts and holds at its fsync
    // (keys overlap the compacted ones, so the flushed values must win)
    fill(db, model, FILL + 2, 80, ver);
    assert!(
        rig.ctl.sync.wait_entered(1, 30),
        "the background flush never reached its table fsync"
    );
    let compactions = db.stats().unwrap().compactions;
    let d = db.clone();
    within(60, "compact() beside a held flush", move || d.compact()).unwrap();
    assert_eq!(db.stats().unwrap().compactions, compactions + 1);
}

#[test]
fn b1_a_flush_held_across_a_compaction_commit_is_re_ided_and_survives() {
    let rig = Rig::new(17_001);
    let db = rig.open();
    let mut model = Model::new();
    let mut ver = 0;
    flush_behind_a_compaction(&rig, &db, &mut model, &mut ver);
    rig.ctl.sync.set(false);
    within(60, "background work after the re-id", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    assert_eq!(
        rig.ctl.reid_renames.load(SeqCst),
        1,
        "the flush wasn't re-ided"
    );
    // the flush committed: writes still work (a refused commit sets
    // flush_error and every later write fails once the memtable fills)
    fill(&db, &mut model, 2 * FILL, 80, &mut ver);
    db.flush().unwrap();
    db.wait_for_background();
    check_model(&db, &model, "live");
    rig.assert_no_strays(&db, "live");
    drop(db);
    reopen_and_check(&rig, &model, "b1 clean");
}

fn b1_crash(seed: u64, point: Point) {
    let rig = Rig::new(seed);
    let db = rig.open();
    let mut model = Model::new();
    let mut ver = 0;
    flush_behind_a_compaction(&rig, &db, &mut model, &mut ver);
    rig.ctl.arm(point);
    rig.ctl.sync.set(false);
    let crashed = rig.ctl.wait_crashed(30);
    rig.release_all();
    assert!(crashed, "{point:?} never reached");
    drop_within(db, 30, "dropping the pre-crash engine");
    reopen_and_check(&rig, &model, &format!("{point:?}"));
}

#[test]
fn b1_crash_instead_of_the_re_id_rename() {
    b1_crash(17_002, Point::ReidRenameBefore);
}

#[test]
fn b1_crash_after_the_re_id_rename_before_its_dir_sync() {
    b1_crash(17_003, Point::ReidRenameAfter);
}

#[test]
fn b1_crash_after_the_re_id_rename_is_durable_before_the_append() {
    b1_crash(17_004, Point::ReidRenameSynced);
}

// The flush commit after a re-id: its MANIFEST fsync crashes (the record is
// lost) or fails (the record landed, the handle is poisoned).
#[test]
fn b1_crash_at_the_re_ided_flush_commit() {
    let rig = Rig::new(17_005);
    let db = rig.open();
    let mut model = Model::new();
    let mut ver = 0;
    flush_behind_a_compaction(&rig, &db, &mut model, &mut ver);
    rig.ctl.arm(Point::ManifestSync);
    rig.ctl.sync.set(false);
    let crashed = rig.ctl.wait_crashed(30);
    rig.release_all();
    assert!(crashed);
    assert_eq!(rig.ctl.reid_renames.load(SeqCst), 1);
    drop_within(db, 30, "drop");
    reopen_and_check(&rig, &model, "re-ided commit crash");
}

#[test]
fn b1_failed_fsync_of_the_re_ided_flush_commit_then_clean_reopen() {
    let rig = Rig::new(17_006);
    let db = rig.open();
    let mut model = Model::new();
    let mut ver = 0;
    flush_behind_a_compaction(&rig, &db, &mut model, &mut ver);
    rig.ctl.manifest_fail_once.store(true, SeqCst);
    rig.ctl.sync.set(false);
    within(60, "background after a failed commit", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    rig.release_all();
    assert_eq!(rig.ctl.reid_renames.load(SeqCst), 1);
    drop_within(db, 30, "drop");
    // no crash: the record that landed before the failed fsync is read back
    reopen_and_check(&rig, &model, "re-ided commit fsync failure");
}

// ---------------------------------------------------------------- crash points in a background merge

// L0 reaches the trigger and the background merge starts; it is held as it
// opens its first input (after the reservation was committed). Then `point`
// is armed, the merge released, and the test waits for the crash.
fn merge_crash(seed: u64, point: Point) {
    let rig = Rig::new(seed);
    let db = rig.open();
    let mut model = Model::new();
    let mut ver = 0;
    make_l0(&db, &mut model, L0_TRIGGER - 1, &mut ver);
    rig.ctl.read.set(true);
    make_l0(&db, &mut model, 1, &mut ver);
    let started = rig.ctl.read.wait_entered(1, 30);
    if !started {
        rig.release_all();
        panic!("the background merge never started");
    }
    rig.ctl.arm(point);
    rig.ctl.read.set(false);
    let crashed = rig.ctl.wait_crashed(30);
    rig.release_all();
    assert!(crashed, "{point:?} never reached");
    drop_within(db, 30, "dropping the pre-crash engine");
    reopen_and_check(&rig, &model, &format!("{point:?}"));
}

#[test]
fn crash_mid_merge_at_an_output_fsync() {
    merge_crash(17_010, Point::TableSync);
}

#[test]
fn crash_at_the_compaction_commit_before_it_lands() {
    merge_crash(17_011, Point::ManifestSync);
}

#[test]
fn crash_right_after_the_compaction_commit_lands() {
    merge_crash(17_012, Point::ManifestSynced);
}

#[test]
fn crash_after_the_commit_at_the_first_input_unlink() {
    merge_crash(17_013, Point::TableRemove);
}

// crash while the merge is held right after its reservation
#[test]
fn crash_between_reserve_and_merge() {
    let rig = Rig::new(17_014);
    let db = rig.open();
    let mut model = Model::new();
    let mut ver = 0;
    make_l0(&db, &mut model, L0_TRIGGER - 1, &mut ver);
    rig.ctl.read.set(true);
    make_l0(&db, &mut model, 1, &mut ver);
    let started = rig.ctl.read.wait_entered(1, 30);
    rig.ctl.crash();
    rig.release_all();
    assert!(started, "the background merge never started");
    drop_within(db, 30, "drop");
    reopen_and_check(&rig, &model, "reserve");
}

// A commit whose MANIFEST fsync fails (the record landed) and then a crash
// that drops the unsynced record: the inputs must still be there.
#[test]
fn failed_commit_fsync_then_crash() {
    let rig = Rig::new(17_015);
    let db = rig.open();
    let mut model = Model::new();
    let mut ver = 0;
    make_l0(&db, &mut model, L0_TRIGGER - 1, &mut ver);
    rig.ctl.read.set(true);
    make_l0(&db, &mut model, 1, &mut ver);
    let started = rig.ctl.read.wait_entered(1, 30);
    rig.ctl.manifest_fail_once.store(true, SeqCst);
    rig.ctl.read.set(false);
    assert!(started);
    within(60, "background after the failed commit", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    let fired = !rig.ctl.manifest_fail_once.load(SeqCst);
    rig.release_all();
    assert!(fired, "the failing fsync was never reached");
    assert_eq!(db.stats().unwrap().compactions, 0);
    rig.ctl.crash();
    drop_within(db, 30, "drop");
    reopen_and_check(&rig, &model, "failed commit + crash");
}

// ---------------------------------------------------------------- shutdown, rate

// Drop while a job crawls at 1 byte/s: returns quickly, leaves no outputs.
#[test]
fn drop_during_a_throttled_job_returns_fast_and_leaves_nothing() {
    let rig = Rig::new(17_020);
    let db = rig.open();
    db.set_compaction_rate(1);
    let mut model = Model::new();
    let mut ver = 0;
    make_l0(&db, &mut model, L0_TRIGGER, &mut ver);
    // the merge has opened its inputs and is sleeping in the limiter
    assert!(rig.ctl.read.wait_entered(1, 30), "no merge started");
    thread::sleep(Duration::from_millis(50));
    let t = Instant::now();
    drop_within(db, 10, "drop during a throttled job");
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "drop took {:?}",
        t.elapsed()
    );
    let db = rig.open();
    // the reopened engine compacts (unthrottled: the rate isn't persisted)
    within(60, "reopen compaction", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    check_model(&db, &model, "after drop");
    rig.assert_no_strays(&db, "after drop");
}

// Same, with the flush thread parked on the L0 stop behind the crawling job
// and a full memtable pending: drop still returns, and nothing is lost.
#[test]
fn drop_with_the_flush_thread_parked_on_the_l0_stop() {
    let rig = Rig::new(17_021);
    let db = rig.open();
    db.set_compaction_rate(1);
    let mut model = Model::new();
    let mut ver = 0;
    // flush() doesn't wait on the stop: L0 climbs past it
    make_l0(&db, &mut model, L0_STOP, &mut ver);
    // exactly a full memtable (one more put would wait for room, by design):
    // the background flush is asked and parks on the stop before freezing it
    let d = db.clone();
    let (m, _) = within(60, "filling one memtable", move || {
        let mut m = Model::new();
        fill(&d, &mut m, FILL, 80, &mut ver);
        (m, ver)
    });
    model.extend(m);
    thread::sleep(Duration::from_millis(200));
    let tables = db.sstable_count().unwrap();
    assert!(tables >= L0_STOP, "{tables} tables");
    let t = Instant::now();
    drop_within(db, 15, "drop with a flush parked on the L0 stop");
    assert!(
        t.elapsed() < Duration::from_secs(8),
        "drop took {:?}",
        t.elapsed()
    );
    reopen_and_check(&rig, &model, "parked flush");
}

// The rate flips between extremes while merges run; nothing panics or
// wedges, the limit is honoured enough to finish, and the data matches.
#[test]
fn rate_changes_mid_job_from_another_thread() {
    let rig = Rig::new(17_022);
    let db = rig.open();
    let stop = Arc::new(AtomicBool::new(false));
    let flips = Arc::new(AtomicU64::new(0));
    let flipper = {
        let (db, stop, flips) = (db.clone(), stop.clone(), flips.clone());
        thread::spawn(move || {
            let rates = [1u64, 0, 7, u64::MAX, 1 << 10, 0, 1 << 30, 3, 0];
            let mut i = 0;
            while !stop.load(SeqCst) {
                db.set_compaction_rate(rates[i % rates.len()]);
                assert_eq!(db.compaction_rate(), rates[i % rates.len()]);
                i += 1;
                flips.fetch_add(1, SeqCst);
                thread::sleep(Duration::from_millis(3));
            }
        })
    };
    let mut model = Model::new();
    let mut ver = 0;
    let (db2, mut m2) = (db.clone(), Model::new());
    let res = within(240, "writes under flipping rates", move || {
        let mut v = 0;
        fill(&db2, &mut m2, (L0_STOP + 8) * FILL, 300, &mut v);
        (m2, v)
    });
    model.append(&mut res.0.clone());
    ver += res.1;
    stop.store(true, SeqCst);
    flipper.join().unwrap();
    assert!(flips.load(SeqCst) > 10);
    db.set_compaction_rate(0);
    db.compact().unwrap();
    within(120, "settle", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    // compaction must not have paused: more L0 work gets compacted
    let before = db.stats().unwrap().compactions;
    make_l0(&db, &mut model, L0_TRIGGER, &mut ver);
    within(120, "settle 2", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    assert!(
        db.stats().unwrap().compactions > before,
        "compaction paused"
    );
    check_model(&db, &model, "rate flips");
    rig.assert_no_strays(&db, "rate flips");
    drop(db);
    reopen_and_check(&rig, &model, "rate flips");
}

// ---------------------------------------------------------------- compact() racing the background

#[test]
fn compact_races_the_background_thread_repeatedly() {
    let rig = Rig::new(17_030);
    let db = rig.open();
    let model = Arc::new(Mutex::new(Model::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(AtomicU64::new(0));
    let writer = {
        let (db, model, stop, progress) =
            (db.clone(), model.clone(), stop.clone(), progress.clone());
        thread::spawn(move || -> Result<u64, String> {
            let mut v = 0u64;
            while !stop.load(SeqCst) {
                progress.store(v, SeqCst);
                let k = format!("w{:04}", v % 200);
                v += 1;
                let value = val(&k, v, VALUE / 2);
                if v.is_multiple_of(11) {
                    db.delete(&k).map_err(|e| format!("delete: {e}"))?;
                    model.lock().unwrap().insert(k, None);
                } else {
                    db.put(&k, &value).map_err(|e| format!("put: {e}"))?;
                    model.lock().unwrap().insert(k, Some(value));
                }
            }
            Ok(v)
        })
    };
    for round in 0..25u64 {
        // alternate throttled and unthrottled background jobs
        db.set_compaction_rate(if round % 2 == 0 { 1 << 12 } else { 0 });
        let d = db.clone();
        let r = within(120, "compact() racing the bg thread", move || d.compact());
        if let Err(e) = r {
            stop.store(true, SeqCst);
            let _ = writer.join();
            panic!("compact() round {round}: {e}");
        }
        // about two memtables of writes between rounds: flushes and background
        // compactions run between (and during) the compact() calls
        let at = progress.load(SeqCst);
        let end = Instant::now() + Duration::from_secs(60);
        while progress.load(SeqCst) < at + 2 * FILL as u64 * 2 && Instant::now() < end {
            thread::sleep(Duration::from_millis(1));
        }
    }
    stop.store(true, SeqCst);
    let writes = within(120, "writer", move || writer.join().unwrap()).unwrap();
    assert!(writes > 25 * FILL as u64, "only {writes} writes");
    db.set_compaction_rate(0);
    within(120, "settle", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    let model = model.lock().unwrap().clone();
    check_model(&db, &model, "compact races");
    rig.assert_no_strays(&db, "compact races");
    drop(db);
    reopen_and_check(&rig, &model, "compact races");
}

// ---------------------------------------------------------------- many writers, readers, scans

// 6 writers (puts, deletes, batches) on their own key ranges, a "bank" writer
// moving money between accounts in batches, getters checking versions never
// go backwards and never error, scanners checking the bank's total, and a
// thread calling compact() now and then; all through many flushes and
// background compactions (B1 commits interleave naturally).
#[test]
fn writers_readers_and_scans_through_flushes_and_compactions_vs_model() {
    let rig = Rig::new(17_040);
    let db = rig.open();
    const WRITERS: usize = 6;
    const PER: usize = 500;
    const KEYS: usize = 40;
    const ACCOUNTS: usize = 10;
    const TOTAL: i64 = 1000 * ACCOUNTS as i64;
    {
        let mut b = WriteBatch::new();
        for a in 0..ACCOUNTS {
            b.put(&format!("bank:{a}"), "1000");
        }
        db.write(b).unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    // last acked version per key, for the getters' monotonic check
    let acked: Arc<Vec<AtomicU64>> =
        Arc::new((0..WRITERS * KEYS).map(|_| AtomicU64::new(0)).collect());

    let mut writers = Vec::new();
    for w in 0..WRITERS {
        let (db, acked) = (db.clone(), acked.clone());
        writers.push(thread::spawn(move || -> Result<Model, String> {
            let mut model = Model::new();
            let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ (w as u64 * 7919);
            for i in 0..PER {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let ver = (i + 1) as u64;
                let slot = (seed % KEYS as u64) as usize;
                let k = format!("w{w}:{slot:03}");
                match seed % 10 {
                    0 => {
                        db.delete(&k).map_err(|e| format!("delete {k}: {e}"))?;
                        model.insert(k, None);
                    }
                    1 | 2 => {
                        let k2 = format!("w{w}:{:03}", (slot + 1) % KEYS);
                        let mut b = WriteBatch::new();
                        let (v1, v2) = (val(&k, ver, VALUE / 2), val(&k2, ver, VALUE / 2));
                        b.put(&k, &v1).delete(&k2).put(&k2, &v2);
                        db.write(b).map_err(|e| format!("batch {k}: {e}"))?;
                        model.insert(k2.clone(), Some(v2));
                        model.insert(k, Some(v1));
                        acked[w * KEYS + (slot + 1) % KEYS].store(ver, SeqCst);
                    }
                    _ => {
                        let v = val(&k, ver, VALUE / 2);
                        db.put(&k, &v).map_err(|e| format!("put {k}: {e}"))?;
                        model.insert(k, Some(v));
                    }
                }
                if model
                    .get(&format!("w{w}:{slot:03}"))
                    .is_some_and(|v| v.is_some())
                {
                    acked[w * KEYS + slot].store(ver, SeqCst);
                }
            }
            Ok(model)
        }));
    }
    let bank = {
        let (db, stop) = (db.clone(), stop.clone());
        thread::spawn(move || -> Result<Vec<i64>, String> {
            let mut bal = vec![1000i64; ACCOUNTS];
            let mut n = 0u64;
            while !stop.load(SeqCst) {
                n += 1;
                let (a, b) = (
                    (n % ACCOUNTS as u64) as usize,
                    ((n * 7 + 3) % ACCOUNTS as u64) as usize,
                );
                if a == b {
                    continue;
                }
                let amt = (n % 37) as i64;
                bal[a] -= amt;
                bal[b] += amt;
                let mut batch = WriteBatch::new();
                batch.put(&format!("bank:{a}"), &bal[a].to_string());
                batch.put(&format!("bank:{b}"), &bal[b].to_string());
                db.write(batch).map_err(|e| format!("bank: {e}"))?;
            }
            Ok(bal)
        })
    };
    let mut readers = Vec::new();
    for r in 0..3 {
        let (db, stop, errors, acked) = (db.clone(), stop.clone(), errors.clone(), acked.clone());
        readers.push(thread::spawn(move || {
            let mut i = r;
            while !stop.load(SeqCst) {
                i = (i + 13) % (WRITERS * KEYS);
                let floor = acked[i].load(SeqCst);
                let k = format!("w{}:{:03}", i / KEYS, i % KEYS);
                match db.get(&k) {
                    Err(e) => errors.lock().unwrap().push(format!("get {k}: {e}")),
                    Ok(Some(v)) => {
                        let got = ver_of(&v);
                        if !v.starts_with(&k) {
                            errors
                                .lock()
                                .unwrap()
                                .push(format!("get {k}: wrong value {}", &v[..30]));
                        }
                        // a later delete may hide it, but never an older version
                        // versions only grow per writer: an older one than
                        // the last acked put is a lost update
                        if got < floor {
                            errors
                                .lock()
                                .unwrap()
                                .push(format!("get {k}: version {got} < acked {floor}"));
                        }
                    }
                    Ok(None) => {}
                }
            }
        }));
    }
    let mut scanners = Vec::new();
    for _ in 0..2 {
        let (db, stop, errors) = (db.clone(), stop.clone(), errors.clone());
        scanners.push(thread::spawn(move || {
            let mut scans = 0u64;
            while !stop.load(SeqCst) {
                let s = match db.scan_prefix("bank:") {
                    Ok(s) => s,
                    Err(e) => {
                        errors.lock().unwrap().push(format!("scan: {e}"));
                        continue;
                    }
                };
                let rows: Result<Vec<_>, _> = match s.iter() {
                    Ok(it) => it.collect(),
                    Err(e) => Err(e),
                };
                drop(s);
                match rows {
                    Err(e) => errors.lock().unwrap().push(format!("scan iter: {e}")),
                    Ok(rows) => {
                        let sum: i64 = rows.iter().map(|(_, v)| v.parse::<i64>().unwrap()).sum();
                        if rows.len() != ACCOUNTS || sum != TOTAL {
                            errors
                                .lock()
                                .unwrap()
                                .push(format!("scan: {} accounts, total {sum}", rows.len()));
                        }
                    }
                }
                scans += 1;
                thread::sleep(Duration::from_millis(1));
            }
            scans
        }));
    }
    let compactor = {
        let (db, stop, errors) = (db.clone(), stop.clone(), errors.clone());
        thread::spawn(move || {
            let mut n = 0;
            while !stop.load(SeqCst) {
                thread::sleep(Duration::from_millis(150));
                if let Err(e) = db.compact() {
                    errors.lock().unwrap().push(format!("compact: {e}"));
                }
                n += 1;
            }
            n
        })
    };

    let results = within(400, "writers", move || {
        writers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Vec<_>>()
    });
    stop.store(true, SeqCst);
    let bal = within(60, "bank", move || bank.join().unwrap());
    let others = within(60, "readers/scanners/compactor", move || {
        for r in readers {
            r.join().unwrap();
        }
        let scans: u64 = scanners.into_iter().map(|s| s.join().unwrap()).sum();
        (scans, compactor.join().unwrap())
    });
    let mut model = Model::new();
    for r in results {
        model.append(&mut r.unwrap());
    }
    let bal = bal.unwrap();
    for (a, b) in bal.iter().enumerate() {
        model.insert(format!("bank:{a}"), Some(b.to_string()));
    }
    let errs = errors.lock().unwrap().clone();
    assert!(
        errs.is_empty(),
        "{} errors, first: {:?}",
        errs.len(),
        &errs[..errs.len().min(5)]
    );
    assert!(others.0 > 10, "only {} scans", others.0);
    within(120, "settle", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    let stats = db.stats().unwrap();
    assert!(stats.compactions >= 2, "{stats:?}");
    check_model(&db, &model, "concurrent");
    rig.assert_no_strays(&db, "concurrent");
    drop(db);
    reopen_and_check(&rig, &model, "concurrent");
}

// ---------------------------------------------------------------- L0 stop with a failing / panicking merge

// Writers parked on the L0 stop behind a held merge; the merge then panics.
// The flush thread must wake (compaction paused), writes finish past the
// stop, and reopen compacts with nothing lost or left behind.
#[test]
fn a_merge_that_panics_while_writers_wait_on_the_l0_stop_releases_them() {
    let rig = Rig::new(17_050);
    let db = rig.open();
    rig.ctl.read.set(true);
    let total = (L0_STOP + 6) * FILL;
    let done = Arc::new(AtomicUsize::new(0));
    let w = {
        let (db, done) = (db.clone(), done.clone());
        thread::spawn(move || -> Result<Model, String> {
            let mut m = Model::new();
            for i in 0..total {
                let k = format!("k{i:05}");
                let v = val(&k, i as u64, VALUE);
                db.put(&k, &v).map_err(|e| format!("put {i}: {e}"))?;
                m.insert(k, Some(v));
                done.fetch_add(1, SeqCst);
            }
            Ok(m)
        })
    };
    let started = rig.ctl.read.wait_entered(1, 60);
    // wait for writes to stall at the stop
    let mut last = done.load(SeqCst);
    let mut quiet = Instant::now();
    let end = Instant::now() + Duration::from_secs(60);
    while quiet.elapsed() < Duration::from_millis(400) && Instant::now() < end {
        thread::sleep(Duration::from_millis(10));
        let now = done.load(SeqCst);
        if now != last {
            last = now;
            quiet = Instant::now();
        }
    }
    let stalled = done.load(SeqCst);
    // the held merge panics when let go
    rig.ctl.read_panic_once.store(true, SeqCst);
    rig.ctl.read.set(false);
    let joined = within(120, "writers after the merge panicked", move || {
        w.join().unwrap()
    });
    rig.release_all();
    assert!(started, "no merge started");
    assert!(stalled < total, "the stop never held writes ({stalled})");
    let model = joined.expect("a write failed after the compaction panic");
    within(60, "settle", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    assert_eq!(
        db.stats().unwrap().compactions,
        0,
        "compaction didn't pause"
    );
    assert!(db.sstable_count().unwrap() > L0_STOP);
    // the panicked job deleted its outputs
    rig.assert_no_strays(&db, "after panic");
    check_model(&db, &model, "after panic");
    drop_within(db, 30, "drop");
    let db = rig.open();
    within(120, "reopen compaction", {
        let db = db.clone();
        move || db.wait_for_background()
    });
    assert!(
        db.stats().unwrap().compactions >= 1,
        "reopen didn't compact"
    );
    check_model(&db, &model, "reopened after panic");
    rig.assert_no_strays(&db, "reopened after panic");
}

// Same with a failure (an I/O error opening an input) instead of a panic,
// then a crash before reopen.
#[test]
fn a_merge_that_fails_at_the_l0_stop_then_a_crash() {
    let rig = Rig::new(17_051);
    let db = rig.open();
    rig.ctl.read.set(true);
    let mut model = Model::new();
    let mut ver = 0;
    let d = db.clone();
    let (m, v) = within(120, "writes to the stop", move || {
        let mut m = Model::new();
        let mut v = 0;
        // flush() ignores the stop: L0 goes to the stop with the merge held
        make_l0(&d, &mut m, L0_STOP, &mut v);
        (m, v)
    });
    model.extend(m);
    ver += v;
    let started = rig.ctl.read.wait_entered(1, 30);
    rig.ctl.read_fail.store(true, SeqCst);
    rig.ctl.read.set(false);
    assert!(started);
    // background writes past the stop: the flush thread must not wait
    let d = db.clone();
    let (m, _) = within(120, "writes past the stop after the failure", move || {
        let mut m = Model::new();
        let mut v = ver;
        fill(&d, &mut m, 4 * FILL, 120, &mut v);
        (m, v)
    });
    model.extend(m);
    rig.release_all();
    rig.ctl.crash();
    drop_within(db, 30, "drop");
    reopen_and_check(&rig, &model, "fail at the stop + crash");
}
