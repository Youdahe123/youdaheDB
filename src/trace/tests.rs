use super::*;
use crate::env::mem::FailedSync;
use crate::env::{Env, EnvFile, EnvListener, EnvLock, EnvStream, EnvThread, MemEnv, ThreadBody};
use crate::log::Logger;
use crate::lsm::Options;
use crate::{Engine, WriteBatch};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

const TICK: Duration = Duration::from_nanos(1000);

/// What a write to the log, its fsync and putting a new log in place cost on
/// TickEnv's clock. All different, so a time under the wrong step shows.
const WRITE: u64 = 10_000;
const SYNC: u64 = 1_000_000;
const ROTATE: u64 = 100_000_000;

/// MemEnv with a clock that moves one tick each time it is read, 100 ticks
/// when a file is opened to be read, and as above for the log. MemEnv's own
/// clock stands still, which would make every duration zero and hide a wrong
/// one.
struct TickEnv {
    mem: Arc<MemEnv>,
    ticks: Arc<AtomicU64>,
    asked: AtomicU64,
    log: Arc<LogFaults>,
}

/// Lets a test stop the log's fsyncs, or make the next one panic.
#[derive(Default)]
struct LogFaults {
    held: Mutex<bool>,
    changed: Condvar,
    waiting: AtomicBool,
    panic: AtomicBool,
}

impl LogFaults {
    fn hold(&self, on: bool) {
        *self.held.lock().unwrap() = on;
        self.changed.notify_all();
    }
}

/// The log, opened for appending.
struct LogFile {
    inner: Box<dyn EnvFile>,
    ticks: Arc<AtomicU64>,
    faults: Arc<LogFaults>,
}

impl Read for LogFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}
impl Write for LogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.ticks.fetch_add(WRITE, SeqCst);
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
impl Seek for LogFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}
impl EnvFile for LogFile {
    fn sync_all(&self) -> io::Result<()> {
        if self.faults.panic.swap(false, SeqCst) {
            panic!("simulated panic in the log's fsync");
        }
        let mut held = self.faults.held.lock().unwrap();
        while *held {
            self.faults.waiting.store(true, SeqCst);
            held = self.faults.changed.wait(held).unwrap();
        }
        self.ticks.fetch_add(SYNC, SeqCst);
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
}

impl Env for TickEnv {
    fn now(&self) -> Duration {
        let now = at_tick(self.ticks.fetch_add(1, SeqCst) + 1);
        // after the tick: a test that waits for this read then moves the clock
        self.asked.fetch_add(1, SeqCst);
        now
    }
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.ticks.fetch_add(100, SeqCst);
        self.mem.open_read(path)
    }
    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.mem.open_rw(path)
    }
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        Ok(Box::new(LogFile {
            inner: self.mem.open_append(path)?,
            ticks: self.ticks.clone(),
            faults: self.log.clone(),
        }))
    }
    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.mem.create_truncate(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if to.extension().is_some_and(|e| e == "log") {
            self.ticks.fetch_add(ROTATE, SeqCst);
        }
        self.mem.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.mem.remove_file(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.mem.read_dir(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.mem.create_dir_all(path)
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
        self.mem.sync_dir(path)
    }
    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.mem.lock_file(path)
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
    fn listen(&self, addr: SocketAddr) -> io::Result<Box<dyn EnvListener>> {
        self.mem.listen(addr)
    }
    fn connect(&self, addr: SocketAddr, timeout: Duration) -> io::Result<Box<dyn EnvStream>> {
        self.mem.connect(addr, timeout)
    }
    fn fill_secure_random(&self, buf: &mut [u8]) -> io::Result<()> {
        self.mem.fill_secure_random(buf)
    }
    fn create_private(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.mem.create_private(path)
    }
    fn is_private(&self, path: &Path) -> io::Result<bool> {
        self.mem.is_private(path)
    }
}

fn at_tick(n: u64) -> Duration {
    Duration::from_nanos(n * TICK.as_nanos() as u64)
}

/// Compaction never starts by itself, so a test decides what is in each level.
fn open() -> (Engine, Arc<TickEnv>) {
    let env = Arc::new(TickEnv {
        mem: Arc::new(MemEnv::new(7)),
        ticks: Arc::default(),
        asked: AtomicU64::new(0),
        log: Arc::default(),
    });
    let opts = Options {
        l0_trigger: 100_000,
        l0_stop: 200_000,
        ..Options::default()
    };
    let db = Engine::open_with_options(&(env.clone() as EnvRef), "/db", opts).unwrap();
    (db, env)
}

/// One flushed table holding `keys`.
fn table(db: &Engine, keys: &[&str]) {
    let mut batch = WriteBatch::new();
    for k in keys {
        batch.put(k, "v");
    }
    db.write(batch).unwrap();
    db.flush().unwrap();
}

fn traced(db: &Engine, key: &str) -> (Option<String>, Trace) {
    let (found, trace) = db.get_traced(key);
    let found = found.unwrap();
    assert_eq!(found, db.get(key).unwrap(), "a trace changed the answer");
    check_times(&trace);
    (found, trace)
}

/// Steps are in order, don't overlap and fit in the total.
fn check_times(t: &Trace) {
    let mut end = Duration::ZERO;
    for e in &t.events {
        assert!(e.at >= end, "{t}");
        assert!(e.took >= TICK, "{t}");
        end = e.at + e.took;
    }
    assert!(end < t.total, "{t}");
    assert!(t.totals.in_steps < t.total);
}

fn steps(t: &Trace) -> Vec<Step> {
    t.events.iter().map(|e| e.step).collect()
}

fn memtable(outcome: Outcome) -> Step {
    Step::Memtable {
        frozen: false,
        outcome,
    }
}

#[test]
fn memtable_hit_stops_there() {
    let (db, _env) = open();
    table(&db, &["a"]);
    db.put("a", "new").unwrap();
    let (found, t) = traced(&db, "a");
    assert_eq!(found.as_deref(), Some("new"));
    assert_eq!(steps(&t), [Step::ReadLock, memtable(Outcome::Found)]);
    assert_eq!(t.totals.block_reads, 0);
    // two clock reads a step, and one each side: exact on this clock
    assert_eq!(t.total, TICK * 5);
    assert_eq!(t.totals.in_steps, TICK * 2);
    assert_eq!(t.totals.lock_wait, TICK);
}

#[test]
fn frozen_memtable_hit() {
    let (db, _env) = open();
    db.put("a", "1").unwrap();
    // step one of a flush, without the rest
    db.freeze_for_test();
    db.put("b", "2").unwrap();
    let (_, t) = traced(&db, "a");
    let hit = Step::Memtable {
        frozen: true,
        outcome: Outcome::Found,
    };
    assert_eq!(
        steps(&t),
        [Step::ReadLock, memtable(Outcome::NotFound), hit]
    );
}

#[test]
fn level_zero_is_searched_newest_first_and_blooms_skip() {
    let (db, _env) = open();
    table(&db, &["a", "k", "z"]);
    table(&db, &["a", "z"]); // newer, without k
    let (_, t) = traced(&db, "k");
    let [Step::ReadLock, Step::Memtable { .. }, Step::BloomSkip {
        level: 0,
        table: new,
    }, Step::BlockRead {
        level: 0,
        table: old,
        bytes,
        outcome: Outcome::Found,
        ..
    }] = steps(&t)[..]
    else {
        panic!("{t}");
    };
    assert!(new > old);
    assert!(bytes > 0);
    assert_eq!((t.totals.bloom_skips, t.totals.block_reads), (1, 1));
    assert_eq!(t.totals.block_bytes, bytes);
    // opening the file cost 100 ticks here, and the read says so
    assert!(t.events[3].took > TICK * 100, "{t}");
    assert!(t.events[2].took < TICK * 100, "{t}");
}

#[test]
fn a_level_that_does_not_cover_the_key_is_skipped() {
    let (db, _env) = open();
    table(&db, &["f", "m"]);
    table(&db, &["f", "m"]); // a lone table has nothing to merge with
    db.compact().unwrap();
    let (_, hit) = traced(&db, "f");
    let Some(Step::BlockRead { level, .. }) = steps(&hit).last().copied() else {
        panic!("{hit}");
    };
    assert!(level > 0, "compaction left the table in L0");
    for outside in ["a", "x"] {
        let (found, t) = traced(&db, outside);
        assert_eq!(found, None);
        // empty levels aren't mentioned
        assert_eq!(steps(&t)[2..], [Step::LevelSkip { level }]);
        assert_eq!(t.totals.level_skips, 1);
    }
}

#[test]
fn a_tombstone_stops_the_search_in_any_layer() {
    let (db, _env) = open();
    table(&db, &["a", "b"]);
    db.delete("a").unwrap();
    let (found, t) = traced(&db, "a");
    assert_eq!(found, None);
    assert_eq!(steps(&t), [Step::ReadLock, memtable(Outcome::Deleted)]);

    db.flush().unwrap(); // the tombstone is now the newer of two tables
    let (found, t) = traced(&db, "a");
    assert_eq!(found, None);
    assert!(
        matches!(
            steps(&t)[2..],
            [Step::BlockRead {
                outcome: Outcome::Deleted,
                ..
            }]
        ),
        "{t}"
    );
}

#[test]
fn a_bloom_false_positive_is_a_read_that_found_nothing() {
    let (db, _env) = open();
    let keys: Vec<String> = (0..500).map(|i| format!("k{i:04}")).collect();
    table(&db, &keys.iter().map(String::as_str).collect::<Vec<_>>());
    // about 1 in 100 get through; the seed is fixed, so this always ends alike
    let t = (0..5000)
        .map(|i| traced(&db, &format!("k{:04}x", i % 499).repeat(1 + i / 499)).1)
        .find(|t| t.totals.block_reads == 1)
        .expect("no false positive in 5000 keys");
    assert!(
        matches!(
            steps(&t)[2..],
            [Step::BlockRead {
                outcome: Outcome::NotFound,
                ..
            }]
        ),
        "{t}"
    );
    assert_eq!(t.totals.bloom_skips, 0);
}

#[test]
fn a_key_before_a_table_that_its_filter_lets_through_is_a_range_skip() {
    let (db, _env) = open();
    let keys: Vec<String> = (0..500).map(|i| format!("k{i:04}")).collect();
    table(&db, &keys.iter().map(String::as_str).collect::<Vec<_>>());
    let t = (0..5000)
        .map(|i| traced(&db, &format!("a{i}")).1)
        .find(|t| t.totals.bloom_skips == 0)
        .expect("no false positive in 5000 keys");
    assert!(
        matches!(steps(&t)[2..], [Step::RangeSkip { level: 0, .. }]),
        "{t}"
    );
    assert_eq!((t.totals.range_skips, t.totals.block_reads), (1, 0));
}

#[test]
fn a_read_reports_its_own_block_only() {
    let (db, env) = open();
    let keys: Vec<String> = (0..2000).map(|i| format!("k{i:04}")).collect();
    table(&db, &keys.iter().map(String::as_str).collect::<Vec<_>>());
    let files = env.mem.read_dir(Path::new("/db")).unwrap();
    let sst = files
        .iter()
        .find(|p| p.extension().is_some_and(|e| e == "sst"))
        .unwrap();
    let len = env.mem.open_read(sst).unwrap().len().unwrap();
    let mut blocks = std::collections::BTreeMap::new();
    for k in &keys {
        let (_, t) = traced(&db, k);
        let Some(&Step::BlockRead { offset, bytes, .. }) = steps(&t).last() else {
            panic!("{t}");
        };
        blocks.insert(offset, bytes);
    }
    // back to back, about 4 KiB each, and inside the file
    assert!(blocks.len() > 5, "{blocks:?}");
    let mut next = *blocks.keys().next().unwrap();
    for (&offset, &bytes) in &blocks {
        assert_eq!(offset, next, "{blocks:?}");
        assert!(bytes < 8192, "{blocks:?}");
        next = offset + bytes;
    }
    assert!(next < len);
}

#[test]
fn a_failed_read_still_returns_its_trace() {
    let (db, env) = open();
    table(&db, &["a", "b"]);
    let sst = env.mem.read_dir(Path::new("/db")).unwrap();
    let sst = sst
        .iter()
        .find(|p| p.extension().is_some_and(|e| e == "sst"))
        .unwrap();
    env.mem.create_truncate(sst).unwrap(); // the table's bytes are gone
    let (result, t) = db.get_traced("a");
    result.unwrap_err();
    check_times(&t);
    assert!(
        matches!(
            steps(&t)[2..],
            [Step::BlockRead {
                outcome: Outcome::Error,
                ..
            }]
        ),
        "{t}"
    );
}

#[test]
fn a_wait_for_the_lock_is_reported_as_one() {
    let (db, env) = open();
    db.put("a", "1").unwrap();
    db.wait_for_background();
    let reader = db.clone();
    let mut waiting = None;
    db.with_readers_blocked(|| {
        let before = env.asked.load(SeqCst);
        waiting = Some(std::thread::spawn(move || reader.get_traced("a").1));
        // the trace's start, then the start of its wait
        for _ in 0..5000 {
            if env.asked.load(SeqCst) >= before + 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        env.ticks.fetch_add(5000, SeqCst);
    });
    let t = waiting.unwrap().join().unwrap();
    check_times(&t);
    assert_eq!(t.totals.lock_wait, TICK * 5001, "{t}");
    assert_eq!(t.events[0].step, Step::ReadLock);
    assert_eq!(t.events[1].took, TICK, "{t}");
}

#[test]
fn a_refused_key_gives_an_empty_trace() {
    let (db, _env) = open();
    let (result, t) = db.get_traced("\0docs");
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert!(t.events.is_empty());
}

#[test]
fn a_long_trace_is_capped_but_its_totals_are_not() {
    let (db, _env) = open();
    for _ in 0..300 {
        table(&db, &["a", "z"]);
    }
    let (_, t) = traced(&db, "a-missing");
    assert_eq!(t.events.len(), MAX_EVENTS);
    // the lock, the memtable and 300 tables
    assert_eq!(t.dropped, 302 - MAX_EVENTS as u64);
    assert_eq!(t.totals.bloom_skips + t.totals.block_reads, 300);
    assert!(t.to_string().contains("46 more steps not listed"), "{t}");
}

#[test]
fn an_untraced_get_never_reads_the_clock() {
    let (db, env) = open();
    table(&db, &["a", "b"]);
    db.wait_for_background();
    let before = env.asked.load(SeqCst);
    for key in ["a", "b", "aa", "zz"] {
        db.get(key).unwrap();
    }
    assert_eq!(env.asked.load(SeqCst), before);
    let _ = db.get_traced("a");
    assert!(env.asked.load(SeqCst) > before);
}

fn sample() -> Trace {
    let event = |at, took, step| TraceEvent {
        at: Duration::from_nanos(at),
        took: Duration::from_nanos(took),
        step,
    };
    Trace {
        op: Op::Get,
        total: Duration::from_nanos(90_500),
        events: vec![
            event(100, 50, Step::ReadLock),
            event(200, 40, memtable(Outcome::NotFound)),
            event(300, 60, Step::BloomSkip { level: 0, table: 9 }),
            event(400, 10, Step::RangeSkip { level: 0, table: 8 }),
            event(500, 20, Step::LevelSkip { level: 1 }),
            event(
                600,
                89_000,
                Step::BlockRead {
                    level: 2,
                    table: 3,
                    offset: 4096,
                    bytes: 4100,
                    outcome: Outcome::Found,
                },
            ),
        ],
        dropped: 0,
        totals: Totals {
            in_steps: Duration::from_nanos(89_180),
            lock_wait: Duration::from_nanos(50),
            level_skips: 1,
            bloom_skips: 1,
            range_skips: 1,
            block_reads: 1,
            block_bytes: 4100,
            ..Totals::default()
        },
    }
}

// the layout is a promise: change it only with a new "v"
#[test]
fn json_layout_is_stable() {
    let json = sample().to_json();
    assert_eq!(
        json,
        concat!(
            r#"{"v":1,"op":"get","total_ns":90500,"events":["#,
            r#"{"at_ns":100,"took_ns":50,"step":"read_lock"},"#,
            r#"{"at_ns":200,"took_ns":40,"step":"memtable","frozen":false,"outcome":"not_found"},"#,
            r#"{"at_ns":300,"took_ns":60,"step":"bloom_skip","level":0,"table":9},"#,
            r#"{"at_ns":400,"took_ns":10,"step":"range_skip","level":0,"table":8},"#,
            r#"{"at_ns":500,"took_ns":20,"step":"level_skip","level":1},"#,
            r#"{"at_ns":600,"took_ns":89000,"step":"block_read","level":2,"table":3,"#,
            r#""offset":4096,"bytes":4100,"outcome":"found"}],"dropped":0,"#,
            r#""totals":{"in_steps_ns":89180,"lock_wait_ns":50,"level_skips":1,"#,
            r#""bloom_skips":1,"range_skips":1,"block_reads":1,"block_bytes":4100,"#,
            r#""queue_wait_ns":0,"room_wait_ns":0,"wal_rotate_ns":0,"#,
            r#""wal_write_ns":0,"wal_sync_ns":0}}"#,
        )
    );
    crate::json::parse(&json, crate::json::Limits::default()).unwrap();
}

#[test]
fn text_layout_is_stable() {
    let want = "\
get took 90.50 µs
       0.10 µs       0.05 µs  read lock
       0.20 µs       0.04 µs  memtable: not found
       0.30 µs       0.06 µs  L0 table 9: skipped by its Bloom filter
       0.40 µs       0.01 µs  L0 table 8: key is before its first
       0.50 µs       0.02 µs  L1: no table covers the key
       0.60 µs      89.00 µs  L2 table 3: read 4100 bytes at 4096: found
                     1.32 µs  between steps";
    assert_eq!(sample().to_string(), want);
}

#[test]
fn no_rendering_shows_a_key_or_a_value() {
    let (db, _env) = open();
    db.put("secretkey", "secretvalue").unwrap();
    db.flush().unwrap();
    let (found, t) = traced(&db, "secretkey");
    assert!(found.is_some());
    for text in [t.to_json(), t.to_string(), format!("{t:?}")] {
        assert!(!text.contains("secret"), "{text}");
    }
}

// ---- writes ----

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..10_000 {
        if done() {
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!("timed out waiting until {what}");
}

fn led(t: &Trace) -> bool {
    match t.events[0].step {
        Step::QueueWait { led, .. } => led,
        _ => panic!("{t}"),
    }
}

/// A write's steps: in order and apart, except that a follower's group ran
/// during its queue wait. Either way each moment is in the totals once.
fn check_write(t: &Trace) {
    let end = |e: &TraceEvent| e.at + e.took;
    let queue = &t.events[0];
    for pair in t.events[1..].windows(2) {
        assert!(pair[1].at > end(&pair[0]), "{t}");
    }
    if let Some(first) = t.events.get(1) {
        if led(t) {
            assert!(first.at > end(queue), "{t}");
        } else {
            assert!(first.at > queue.at, "{t}");
            assert!(end(t.events.last().unwrap()) < end(queue), "{t}");
        }
    }
    for e in &t.events {
        assert!(e.took >= TICK && end(e) < t.total, "{t}");
    }
    let s = &t.totals;
    assert_eq!(
        s.in_steps,
        s.queue_wait + s.lock_wait + s.room_wait + s.wal_rotate + s.wal_write + s.wal_sync
    );
    let own = if led(t) {
        &t.events[..]
    } else {
        &t.events[..1]
    };
    assert_eq!(s.in_steps, own.iter().map(|e| e.took).sum(), "{t}");
    assert!(s.in_steps < t.total, "{t}");
    crate::json::parse(&t.to_json(), crate::json::Limits::default()).unwrap();
}

fn alone() -> Step {
    Step::QueueWait {
        led: true,
        group_writes: 1,
    }
}

fn wal_bytes(t: &Trace) -> u64 {
    let found = t.events.iter().find_map(|e| match e.step {
        Step::WalWrite { bytes, .. } => Some(bytes),
        _ => None,
    });
    found.unwrap_or_else(|| panic!("{t}"))
}

fn took(t: &Trace, step: impl Fn(&Step) -> bool) -> Duration {
    let found = t.events.iter().find(|e| step(&e.step));
    found.unwrap_or_else(|| panic!("{t}")).took
}

fn sync_took(t: &Trace) -> Duration {
    took(t, |s| matches!(s, Step::WalSync { .. }))
}

#[test]
fn a_lone_write_leads_itself_and_every_step_is_timed() {
    let (db, env) = open();
    let mut batch = WriteBatch::new();
    batch.put("b", "1").put("c", "2").delete("a");
    let log = Path::new("/db/wal-000000.log");
    let mut len = env.mem.read_all(log).unwrap().len() as u64;
    type Call<'a> = Box<dyn FnOnce() -> (io::Result<()>, Trace) + 'a>;
    let calls: [(Op, Call); 3] = [
        (Op::Put, Box::new(|| db.put_traced("a", "1"))),
        (Op::Delete, Box::new(|| db.delete_traced("b"))),
        (Op::Write, Box::new(|| db.write_traced(batch))),
    ];
    for (op, call) in calls {
        let (result, t) = call();
        result.unwrap();
        check_write(&t);
        let now = env.mem.read_all(log).unwrap().len() as u64;
        let wrote = Step::WalWrite {
            bytes: now - len,
            ok: true,
        };
        len = now;
        assert_eq!(t.op, op);
        assert_eq!(
            steps(&t),
            [alone(), Step::WriteLock, wrote, Step::WalSync { ok: true }]
        );
        assert_eq!(t.totals.queue_wait, TICK);
        assert_eq!(t.totals.lock_wait, TICK);
        assert_eq!(t.totals.wal_write, at_tick(WRITE + 1));
        assert_eq!(t.totals.wal_sync, at_tick(SYNC + 1));
        // the start and the end, and two reads a step
        assert_eq!(t.total, at_tick(WRITE + SYNC + 9));
    }
    assert_eq!(db.get("a").unwrap(), None);
    assert_eq!(db.get("b").unwrap().as_deref(), Some("1"));
}

/// A write whose fsync is stopped, so that what comes next queues behind it.
/// Returns once it is there.
fn blocker(db: &Engine, env: &TickEnv) -> JoinHandle<Trace> {
    env.log.waiting.store(false, SeqCst);
    env.log.hold(true);
    let db = db.clone();
    let first = thread::spawn(move || {
        let (result, t) = db.put_traced("first", "1");
        result.unwrap();
        t
    });
    wait_until("the first fsync is running", || {
        env.log.waiting.load(SeqCst)
    });
    first
}

type TracedCall = JoinHandle<(io::Result<()>, Trace)>;

/// Queues traced puts behind a stopped fsync. They will be one group.
fn queue_traced(db: &Engine, keys: &[&'static str]) -> Vec<TracedCall> {
    let before = db.queued_requests();
    let writes = keys
        .iter()
        .map(|&k| {
            let db = db.clone();
            thread::spawn(move || db.put_traced(k, "v"))
        })
        .collect();
    wait_until("the writes are queued", || {
        db.queued_requests() == before + keys.len()
    });
    writes
}

#[test]
fn a_follower_shows_the_leaders_fsync_inside_its_wait() {
    let (db, env) = open();
    let first = blocker(&db, &env);
    let writes = queue_traced(&db, &["a", "b", "c"]);
    env.ticks.fetch_add(5000, SeqCst); // queued behind the first
    env.log.hold(false);
    assert_eq!(steps(&first.join().unwrap())[0], alone());

    let mut traces = Vec::new();
    for w in writes {
        let (result, t) = w.join().unwrap();
        result.unwrap();
        check_write(&t);
        traces.push(t);
    }
    traces.sort_by_key(|t| !led(t));
    let (leader, followers) = traces.split_first().unwrap();
    assert!(led(leader) && followers.iter().all(|t| !led(t)));
    assert_eq!(leader.totals.wal_sync, at_tick(SYNC + 1));
    // the first write's fsync was part of the wait, this group's was not
    assert!(leader.totals.queue_wait >= at_tick(SYNC + 5000), "{leader}");
    assert!(leader.totals.queue_wait < at_tick(2 * SYNC), "{leader}");
    for t in &traces {
        let Step::QueueWait { group_writes, .. } = t.events[0].step else {
            panic!("{t}");
        };
        assert_eq!(group_writes, 3);
    }
    for t in followers {
        // the same group, seen from another call
        assert_eq!(steps(t)[1..], steps(leader)[1..]);
        for (mine, theirs) in t.events[1..].iter().zip(&leader.events[1..]) {
            assert_eq!(mine.took, theirs.took);
        }
        assert!(t.totals.queue_wait > at_tick(2 * SYNC + WRITE), "{t}");
        assert_eq!(t.totals.wal_sync, Duration::ZERO);
        assert_eq!(t.totals.lock_wait, Duration::ZERO);
    }
}

#[test]
fn a_batch_is_one_write_in_its_group_and_the_bytes_are_the_groups() {
    let (db, env) = open();
    let first = blocker(&db, &env);
    let batch = {
        let db = db.clone();
        thread::spawn(move || {
            let mut batch = WriteBatch::new();
            batch.put("x", "1").put("y", "2").put("z", "3");
            db.write_traced(batch)
        })
    };
    wait_until("the batch is queued", || db.queued_requests() == 1);
    let put = queue_traced(&db, &["a"]).pop().unwrap();
    env.log.hold(false);
    first.join().unwrap();
    for w in [batch, put] {
        let (result, t) = w.join().unwrap();
        result.unwrap();
        check_write(&t);
        assert!(
            matches!(
                t.events[0].step,
                Step::QueueWait {
                    group_writes: 2,
                    ..
                }
            ),
            "{t}"
        );
        // 16 for the frame, then 8 and the key and value for each of four
        assert_eq!(wal_bytes(&t), 16 + 4 * 10);
    }
}

#[test]
fn a_traced_write_is_timed_by_an_untraced_leader() {
    for _ in 0..200 {
        let (db, env) = open();
        let first = blocker(&db, &env);
        let plain = {
            let db = db.clone();
            thread::spawn(move || db.put("plain", "v"))
        };
        wait_until("the plain write is queued", || db.queued_requests() == 1);
        let traced = queue_traced(&db, &["a"]).pop().unwrap();
        env.log.hold(false);
        first.join().unwrap();
        plain.join().unwrap().unwrap();
        let (result, t) = traced.join().unwrap();
        result.unwrap();
        check_write(&t);
        assert_eq!(sync_took(&t), at_tick(SYNC + 1));
        // whichever of the two woke first led
        if !led(&t) {
            return;
        }
    }
    panic!("the plain write never led in 200 tries");
}

#[test]
fn a_write_reports_its_wait_for_the_lock() {
    let (db, env) = open();
    db.wait_for_background();
    let writer = db.clone();
    let mut waiting = None;
    db.with_readers_blocked(|| {
        let before = env.asked.load(SeqCst);
        waiting = Some(thread::spawn(move || writer.put_traced("a", "1")));
        // the start, joining the queue, the group's start, the wait's start
        wait_until("it asks for the lock", || {
            env.asked.load(SeqCst) >= before + 4
        });
        env.ticks.fetch_add(5000, SeqCst);
    });
    let (result, t) = waiting.unwrap().join().unwrap();
    result.unwrap();
    check_write(&t);
    assert_eq!(t.events[1].step, Step::WriteLock);
    assert_eq!(t.totals.lock_wait, TICK * 5001, "{t}");
}

#[test]
fn a_full_memtable_shows_the_wait_for_room() {
    let (db, env) = open();
    db.set_memtable_capacity_for_test(100);
    let flushing = db.flush_guard(); // the background flush can't start
    db.put("big", &"v".repeat(200)).unwrap();
    let before = env.asked.load(SeqCst);
    let writer = db.clone();
    let waiting = thread::spawn(move || writer.put_traced("a", "1"));
    // as for the lock, then the lock's end and the start of this wait
    wait_until("it waits for room", || env.asked.load(SeqCst) >= before + 6);
    env.ticks.fetch_add(5000, SeqCst);
    drop(flushing);
    let (result, t) = waiting.join().unwrap();
    result.unwrap();
    check_write(&t);
    assert!(
        matches!(
            steps(&t)[..],
            [
                Step::QueueWait { led: true, .. },
                Step::WriteLock,
                Step::RoomWait,
                Step::WriteLock,
                Step::WalWrite { ok: true, .. },
                Step::WalSync { ok: true },
            ]
        ),
        "{t}"
    );
    assert!(t.totals.room_wait >= at_tick(5000), "{t}");
    // the flush moves the clock too, so only the first lock's time is known
    assert_eq!(t.events[1].took, TICK, "{t}");
    assert_eq!(t.totals.room_wait, t.events[2].took, "{t}");
}

#[test]
fn a_full_log_is_rotated_before_the_write() {
    let (db, env) = open();
    db.put("big", &"v".repeat(5000)).unwrap(); // the limit is 4096 in tests
    let (result, t) = db.put_traced("a", "1");
    result.unwrap();
    check_write(&t);
    assert!(
        matches!(
            steps(&t)[..],
            [
                _,
                Step::WriteLock,
                Step::WalRotate { ok: true },
                Step::WalWrite { ok: true, .. },
                Step::WalSync { ok: true },
            ]
        ),
        "{t}"
    );
    assert!(t.totals.wal_rotate > at_tick(ROTATE), "{t}");
    assert_eq!(t.totals.wal_sync, at_tick(SYNC + 1), "{t}");
    // only when it happens
    let (_, t) = db.put_traced("b", "1");
    assert_eq!(t.totals.wal_rotate, Duration::ZERO);

    db.put("big", &"v".repeat(5000)).unwrap();
    env.mem.set_full(true);
    let (result, t) = db.put_traced("c", "1");
    result.unwrap_err();
    check_write(&t);
    assert_eq!(steps(&t)[2..], [Step::WalRotate { ok: false }]);
}

#[test]
fn a_failed_log_write_or_fsync_is_the_last_step() {
    let (db, env) = open();
    env.mem.set_full(true);
    let (result, t) = db.put_traced("a", "1");
    result.unwrap_err();
    check_write(&t);
    assert!(
        matches!(steps(&t)[2..], [Step::WalWrite { ok: false, .. }]),
        "{t}"
    );
    env.mem.set_full(false);

    env.mem.fail_sync(1, FailedSync::StaysReadable);
    let (result, t) = db.put_traced("a", "1");
    result.unwrap_err();
    check_write(&t);
    assert!(
        matches!(
            steps(&t)[2..],
            [Step::WalWrite { ok: true, .. }, Step::WalSync { ok: false }]
        ),
        "{t}"
    );
    assert_eq!(t.totals.wal_sync, at_tick(SYNC + 1));
    assert!(t.to_string().contains("log: fsync: failed"), "{t}");

    // the log takes nothing more, so the next write never reaches it
    let (result, t) = db.put_traced("a", "1");
    result.unwrap_err();
    check_write(&t);
    assert_eq!(steps(&t), [alone(), Step::WriteLock]);
}

#[test]
fn a_failed_fsync_reaches_every_trace_in_the_group() {
    let (db, env) = open();
    let first = blocker(&db, &env);
    let writes = queue_traced(&db, &["a", "b"]);
    env.mem.fail_sync(2, FailedSync::StaysReadable); // the first's is next
    env.log.hold(false);
    first.join().unwrap();
    let mut leaders = 0;
    for w in writes {
        let (result, t) = w.join().unwrap();
        result.unwrap_err();
        check_write(&t);
        leaders += led(&t) as u32;
        assert_eq!(steps(&t).last(), Some(&Step::WalSync { ok: false }));
    }
    assert_eq!(leaders, 1);
}

#[test]
fn a_leaders_panic_still_gives_its_followers_a_trace() {
    let (db, env) = open();
    let first = blocker(&db, &env);
    let writes = queue_traced(&db, &["a", "b"]);
    env.log.panic.store(true, SeqCst);
    env.log.hold(false);
    first.join().unwrap();
    let (panicked, returned): (Vec<_>, Vec<_>) = writes
        .into_iter()
        .map(|w| w.join())
        .partition(|r| r.is_err());
    assert_eq!((panicked.len(), returned.len()), (1, 1));
    let (result, t) = returned.into_iter().next().unwrap().unwrap();
    assert!(result.unwrap_err().to_string().contains("panicked"));
    check_write(&t);
    // everything that ended; the fsync didn't
    assert!(
        matches!(
            steps(&t)[..],
            [
                Step::QueueWait {
                    led: false,
                    group_writes: 2,
                },
                Step::WriteLock,
                Step::WalWrite { ok: true, .. },
            ]
        ),
        "{t}"
    );
}

#[test]
fn a_refused_or_empty_write_has_no_steps() {
    let (db, _env) = open();
    let long = "k".repeat(70_000);
    let mut reserved = WriteBatch::new();
    reserved.put("fine", "1").delete("\0docs");
    let mut oversized = WriteBatch::new();
    oversized.put("fine", "1").put(&long, "1");
    for (result, t) in [
        db.put_traced("\0docs", "1"),
        db.put_traced(&long, "1"),
        db.delete_traced("\0docs"),
        db.write_traced(reserved),
        db.write_traced(oversized),
    ] {
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(t.events.is_empty(), "{t}");
    }
    assert_eq!(db.get("fine").unwrap(), None);
    let (result, t) = db.write_traced(WriteBatch::new());
    result.unwrap();
    assert!(t.events.is_empty(), "{t}");
}

#[test]
fn an_untraced_write_never_reads_the_clock() {
    let (db, env) = open();
    db.set_memtable_capacity_for_test(20_000);
    let first = blocker(&db, &env);
    let writers: Vec<_> = (0..4)
        .map(|w| {
            let db = db.clone();
            thread::spawn(move || {
                for i in 0..20 {
                    db.put(&format!("{w}-{i}"), &"v".repeat(1000)).unwrap();
                    db.delete("gone").unwrap();
                    db.put_batch(&[("x", "1"), ("y", "2")]).unwrap();
                }
            })
        })
        .collect();
    wait_until("the writes are queued", || db.queued_requests() == 4);
    let before = env.asked.load(SeqCst);
    env.log.hold(false);
    first.join().unwrap();
    for w in writers {
        w.join().unwrap();
    }
    db.wait_for_background();
    // through groups, full logs and full memtables, the only reads are the
    // first write's: the end of its fsync, and its own end
    assert!(db.sstable_count().unwrap() > 0);
    assert!(!env.mem.exists(Path::new("/db/wal-000000.log")));
    assert_eq!(env.asked.load(SeqCst) - before, 2);
}

fn write_sample(led: bool) -> Trace {
    let event = |at, took, step| TraceEvent {
        at: Duration::from_nanos(at),
        took: Duration::from_nanos(took),
        step,
    };
    let group_writes = 3;
    let mut t = Trace {
        op: Op::Put,
        total: Duration::from_nanos(3_000_000),
        events: vec![
            event(100, 200, Step::QueueWait { led, group_writes }),
            event(400, 50, Step::WriteLock),
            event(500, 1000, Step::RoomWait),
            event(1600, 2000, Step::WalRotate { ok: true }),
            event(
                3700,
                300,
                Step::WalWrite {
                    bytes: 130,
                    ok: true,
                },
            ),
            event(4100, 2_900_000, Step::WalSync { ok: false }),
        ],
        dropped: 0,
        totals: Totals::default(),
    };
    for e in &t.events {
        t.totals.count(e);
    }
    t
}

#[test]
fn json_layout_of_a_write_is_stable() {
    assert_eq!(
        write_sample(true).to_json(),
        concat!(
            r#"{"v":1,"op":"put","total_ns":3000000,"events":["#,
            r#"{"at_ns":100,"took_ns":200,"step":"queue_wait","led":true,"group_writes":3},"#,
            r#"{"at_ns":400,"took_ns":50,"step":"write_lock"},"#,
            r#"{"at_ns":500,"took_ns":1000,"step":"room_wait"},"#,
            r#"{"at_ns":1600,"took_ns":2000,"step":"wal_rotate","ok":true},"#,
            r#"{"at_ns":3700,"took_ns":300,"step":"wal_write","bytes":130,"ok":true},"#,
            r#"{"at_ns":4100,"took_ns":2900000,"step":"wal_sync","ok":false}],"dropped":0,"#,
            r#""totals":{"in_steps_ns":2903550,"lock_wait_ns":50,"level_skips":0,"#,
            r#""bloom_skips":0,"range_skips":0,"block_reads":0,"block_bytes":0,"#,
            r#""queue_wait_ns":200,"room_wait_ns":1000,"wal_rotate_ns":2000,"#,
            r#""wal_write_ns":300,"wal_sync_ns":2900000}}"#,
        )
    );
}

#[test]
fn text_layout_of_a_write_is_stable() {
    let want = "\
put took 3000.00 µs
       0.10 µs       0.20 µs  queue: group of 3, led by this call
       0.40 µs       0.05 µs  write lock
       0.50 µs       1.00 µs  memtable full: waited for a flush
       1.60 µs       2.00 µs  log: new file
       3.70 µs       0.30 µs  log: wrote 130 bytes
       4.10 µs    2900.00 µs  log: fsync: failed
                    96.45 µs  between steps";
    assert_eq!(write_sample(true).to_string(), want);
    let follower = write_sample(false).to_string();
    assert!(follower.contains("µs  queue: group of 3, led by another call\n"));
    assert!(follower.contains("µs    log: wrote 130 bytes\n"));
}

#[test]
fn a_write_trace_shows_no_key_value_or_error() {
    let (db, env) = open();
    let (ok, good) = db.put_traced("secretkey", "secretvalue");
    ok.unwrap();
    env.mem.fail_sync(1, FailedSync::StaysReadable);
    let (result, bad) = db.delete_traced("secretkey");
    let error = result.unwrap_err().to_string();
    for t in [good, bad] {
        for text in [t.to_json(), t.to_string(), format!("{t:?}")] {
            assert!(!text.contains("secret") && !text.contains(&error), "{text}");
        }
    }
}
