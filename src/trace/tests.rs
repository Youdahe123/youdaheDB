use super::*;
use crate::env::{Env, EnvFile, EnvListener, EnvLock, EnvStream, EnvThread, MemEnv, ThreadBody};
use crate::log::Logger;
use crate::lsm::Options;
use crate::{Engine, WriteBatch};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Arc;

const TICK: Duration = Duration::from_nanos(1000);

/// MemEnv with a clock that moves one tick each time it is read, and 100
/// ticks when a file is opened to be read. MemEnv's own clock stands still,
/// which would make every duration zero and hide a wrong one.
struct TickEnv {
    mem: EnvRef,
    ticks: AtomicU64,
    asked: AtomicU64,
}

impl Env for TickEnv {
    fn now(&self) -> Duration {
        self.asked.fetch_add(1, SeqCst);
        TICK * (self.ticks.fetch_add(1, SeqCst) as u32 + 1)
    }
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.ticks.fetch_add(100, SeqCst);
        self.mem.open_read(path)
    }
    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.mem.open_rw(path)
    }
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.mem.open_append(path)
    }
    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.mem.create_truncate(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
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

/// Compaction never starts by itself, so a test decides what is in each level.
fn open() -> (Engine, Arc<TickEnv>) {
    let env = Arc::new(TickEnv {
        mem: Arc::new(MemEnv::new(7)),
        ticks: AtomicU64::new(0),
        asked: AtomicU64::new(0),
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
            r#""bloom_skips":1,"range_skips":1,"block_reads":1,"block_bytes":4100}}"#,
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
