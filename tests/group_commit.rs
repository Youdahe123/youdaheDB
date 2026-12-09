#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! Group commit (#18): concurrent writers share one WAL frame and one fsync,
//! and each is acknowledged only once its own frame is durable.
//!
//! Runs on MemEnv wrapped in `HookEnv`, which counts WAL fsyncs and can hold
//! one open (to pile writers up deterministically) or fail one.

use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use youdaheDB::env::{Env, EnvFile, EnvLock, EnvRef, MemEnv};
use youdaheDB::Engine;

const DIR: &str = "/db";

#[derive(Default)]
struct Hooks {
    // WAL fsyncs started, and finished successfully
    started: AtomicUsize,
    completed: AtomicUsize,
    // while true, every WAL fsync waits inside sync_all
    hold: Mutex<bool>,
    cv: Condvar,
    // the fsync with this 1-based number (counting `started`) fails
    fail_at: AtomicUsize,
}

impl Hooks {
    fn hold(&self, on: bool) {
        *self.hold.lock().unwrap() = on;
        self.cv.notify_all();
    }

    // waits until `n` WAL fsyncs have started
    fn wait_started(&self, n: usize) {
        let mut held = self.hold.lock().unwrap();
        while self.started.load(SeqCst) < n {
            held = self
                .cv
                .wait_timeout(held, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }
}

struct HookEnv {
    inner: EnvRef,
    hooks: Arc<Hooks>,
}

struct HookFile {
    inner: Box<dyn EnvFile>,
    hooks: Arc<Hooks>,
}

impl Read for HookFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for HookFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for HookFile {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

impl EnvFile for HookFile {
    fn sync_all(&self) -> io::Result<()> {
        let n = self.hooks.started.fetch_add(1, SeqCst) + 1;
        self.hooks.cv.notify_all();
        let mut held = self.hooks.hold.lock().unwrap();
        while *held {
            held = self.hooks.cv.wait(held).unwrap();
        }
        drop(held);
        if self.hooks.fail_at.load(SeqCst) == n {
            return Err(io::Error::other("injected fsync failure"));
        }
        self.inner.sync_all()?;
        self.hooks.completed.fetch_add(1, SeqCst);
        Ok(())
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
}

fn is_wal(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("wal-"))
}

impl Env for HookEnv {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.inner.open_read(path)
    }
    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.inner.open_rw(path)
    }
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        let file = self.inner.open_append(path)?;
        if !is_wal(path) {
            return Ok(file);
        }
        Ok(Box::new(HookFile {
            inner: file,
            hooks: self.hooks.clone(),
        }))
    }
    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.inner.create_truncate(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_dir(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.inner.lock_file(path)
    }
    fn now(&self) -> Duration {
        self.inner.now()
    }
    fn next_u64(&self) -> u64 {
        self.inner.next_u64()
    }
}

struct Rig {
    mem: Arc<MemEnv>,
    hooks: Arc<Hooks>,
    env: EnvRef,
}

impl Rig {
    fn new(seed: u64) -> Self {
        let mem = Arc::new(MemEnv::new(seed));
        let hooks = Arc::new(Hooks::default());
        let env: EnvRef = Arc::new(HookEnv {
            inner: mem.clone(),
            hooks: hooks.clone(),
        });
        Rig { mem, hooks, env }
    }

    fn open(&self) -> Engine {
        Engine::open_with_env(&self.env, DIR).unwrap()
    }

    fn syncs(&self) -> usize {
        self.hooks.started.load(SeqCst)
    }
}

fn wait_queued(db: &Engine, n: usize) {
    while db.queued_writes() < n {
        thread::yield_now();
    }
}

type Lead = thread::JoinHandle<io::Result<()>>;
// a follower returns the completed-fsync count at its ack, and its result
type Follower = thread::JoinHandle<(usize, io::Result<()>)>;

/// Holds the first writer inside its fsync, queues `followers` more, lets go.
/// The leader writes `{tag}-lead`, follower i writes `{tag}-{i:03}`.
fn pile_up(rig: &Rig, db: &Engine, followers: usize, tag: &'static str) -> (Lead, Vec<Follower>) {
    let base = rig.syncs();
    rig.hooks.hold(true);
    let lead = {
        let db = db.clone();
        thread::spawn(move || db.put(&format!("{tag}-lead"), "v"))
    };
    rig.hooks.wait_started(base + 1);
    let mut handles = Vec::new();
    for i in 0..followers {
        let db = db.clone();
        let hooks = rig.hooks.clone();
        handles.push(thread::spawn(move || {
            let r = db.put(&format!("{tag}-{i:03}"), &format!("v{i}"));
            // acked only after the group's fsync finished
            (hooks.completed.load(SeqCst), r)
        }));
    }
    // followers can only queue while the leader is held in its fsync: wait
    // until every one of them has
    wait_queued(db, followers);
    (lead, handles)
}

#[test]
fn writers_that_pile_up_share_one_fsync() {
    let rig = Rig::new(1);
    let db = rig.open();
    let base = rig.syncs();
    let (lead, followers) = pile_up(&rig, &db, 31, "g");
    rig.hooks.hold(false);
    lead.join().unwrap().unwrap();
    for h in followers {
        let (completed_at_ack, r) = h.join().unwrap();
        r.unwrap();
        assert!(
            completed_at_ack >= base + 2,
            "a follower returned before its group's fsync completed"
        );
    }
    assert_eq!(
        rig.syncs() - base,
        2,
        "one fsync for the leader, one for the 31 that queued behind it"
    );
    for i in 0..31 {
        assert_eq!(db.get(&format!("g-{i:03}")).unwrap(), Some(format!("v{i}")));
    }

    // power loss right after: every acked write is in a synced frame
    drop(db);
    rig.mem.crash();
    let db = rig.open();
    assert_eq!(db.get("g-lead").unwrap(), Some("v".into()));
    for i in 0..31 {
        assert_eq!(db.get(&format!("g-{i:03}")).unwrap(), Some(format!("v{i}")));
    }
}

#[test]
fn a_lone_writer_still_pays_one_fsync_per_write() {
    let rig = Rig::new(2);
    let db = rig.open();
    let base = rig.syncs();
    for i in 0..20 {
        db.put(&format!("k{i}"), "v").unwrap();
    }
    db.delete("k3").unwrap();
    assert_eq!(rig.syncs() - base, 21);
}

#[test]
fn a_failed_group_fsync_fails_every_writer_in_it() {
    let rig = Rig::new(3);
    let db = rig.open();
    db.put("before", "ok").unwrap();
    let base = rig.syncs();
    // the leader's own fsync is base+1; the group behind it is base+2
    rig.hooks.fail_at.store(base + 2, SeqCst);
    let (lead, followers) = pile_up(&rig, &db, 8, "f");
    rig.hooks.hold(false);
    lead.join().unwrap().unwrap();
    for h in followers {
        let (_, r) = h.join().unwrap();
        assert!(r.is_err(), "a writer in the failed group was acked");
    }
    assert_eq!(rig.syncs() - base, 2);
    // none of the failed group reached the memtable
    for i in 0..8 {
        assert_eq!(db.get(&format!("f-{i:03}")).unwrap(), None);
    }
    // the log handle is poisoned after a failed fsync: writes fail until reopen
    assert!(db.put("after", "x").is_err());

    drop(db);
    rig.mem.crash();
    let db = rig.open();
    assert_eq!(db.get("before").unwrap(), Some("ok".into()));
    assert_eq!(db.get("f-lead").unwrap(), Some("v".into()));
    db.put("after", "x").unwrap();
}

#[test]
fn an_oversized_write_fails_alone() {
    let rig = Rig::new(4);
    let db = rig.open();
    let base = rig.syncs();
    rig.hooks.hold(true);
    let lead = {
        let db = db.clone();
        thread::spawn(move || db.put("lead", "v"))
    };
    rig.hooks.wait_started(base + 1);
    let big = {
        let db = db.clone();
        thread::spawn(move || db.put("big", &"x".repeat(5 * 1024 * 1024)))
    };
    let small: Vec<_> = (0..4)
        .map(|i| {
            let db = db.clone();
            thread::spawn(move || db.put(&format!("s{i}"), "v"))
        })
        .collect();
    // the oversized write is refused before it queues, so 4 will queue
    wait_queued(&db, 4);
    rig.hooks.hold(false);
    lead.join().unwrap().unwrap();
    let err = big.join().unwrap().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    for h in small {
        h.join().unwrap().unwrap();
    }
    assert_eq!(db.get("big").unwrap(), None);
    for i in 0..4 {
        assert_eq!(db.get(&format!("s{i}")).unwrap(), Some("v".into()));
    }
}

// Many writers, many flushes: every acked write survives a power cut, and
// each thread's last write to its own key is the one that wins.
#[test]
fn concurrent_writers_lose_nothing_across_flushes_and_a_crash() {
    let rig = Rig::new(5);
    let db = rig.open();
    let base = rig.syncs();
    let threads = 32;
    let per = 150;
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let db = db.clone();
            thread::spawn(move || {
                for i in 0..per {
                    // ~1 KiB values: 32 * 150 KiB crosses the 4 MiB memtable
                    let v = format!("{t}:{i}:{}", "x".repeat(1024));
                    db.put(&format!("t{t:02}-{i:04}"), &v).unwrap();
                    db.put(&format!("last-{t:02}"), &i.to_string()).unwrap();
                    if i % 10 == 9 {
                        db.delete(&format!("t{t:02}-{:04}", i - 1)).unwrap();
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let writes = threads * (per * 2 + per / 10);
    let syncs = rig.syncs() - base;
    eprintln!("{writes} writes, {syncs} WAL fsyncs");
    assert!(
        db.sstable_count().unwrap() > 0,
        "the test should cross a flush"
    );

    let check = |db: &Engine| {
        for t in 0..threads {
            assert_eq!(
                db.get(&format!("last-{t:02}")).unwrap(),
                Some((per - 1).to_string())
            );
            for i in 0..per {
                let got = db.get(&format!("t{t:02}-{i:04}")).unwrap();
                if i % 10 == 8 {
                    assert_eq!(got, None, "t{t} i{i}: deleted key came back");
                } else {
                    assert_eq!(got, Some(format!("{t}:{i}:{}", "x".repeat(1024))));
                }
            }
        }
    };
    check(&db);
    drop(db);
    rig.mem.crash();
    check(&rig.open());
}

// A group is one frame. If power is lost while its fsync is in flight, the
// disk may keep some of its pages and not others: zero the middle of the
// newest frame, leave its tail, and reopen. The database must open, keep
// every earlier write, and drop the whole group.
#[test]
fn a_hole_in_the_newest_group_drops_the_whole_group() {
    let rig = Rig::new(6);
    let db = rig.open();
    db.put("acked", "yes").unwrap();
    let wal_path = PathBuf::from(DIR).join("wal-000000.log");
    let before = rig.mem.read_all(&wal_path).unwrap().len();
    let (lead, followers) = pile_up(&rig, &db, 16, "h");
    rig.hooks.hold(false);
    lead.join().unwrap().unwrap();
    for h in followers {
        h.join().unwrap().1.unwrap();
    }
    drop(db);

    // frames: [acked][h-lead][group of 16]; the group is everything after
    // the second frame
    let mut bytes = rig.mem.read_all(&wal_path).unwrap();
    let lead_frame = 16 + 8 + "h-lead".len() + 1;
    let group_start = before + lead_frame;
    let group_len = bytes.len() - group_start;
    assert!(group_len > 200);
    for b in &mut bytes[group_start + group_len / 3..group_start + group_len / 2] {
        *b = 0;
    }
    rig.mem.write_all(&wal_path, &bytes).unwrap();

    let db = rig.open();
    assert_eq!(db.get("acked").unwrap(), Some("yes".into()));
    assert_eq!(db.get("h-lead").unwrap(), Some("v".into()));
    for i in 0..16 {
        assert_eq!(
            db.get(&format!("h-{i:03}")).unwrap(),
            None,
            "half a group survived"
        );
    }
    db.put("next", "ok").unwrap();
    drop(db);
    assert_eq!(rig.open().get("next").unwrap(), Some("ok".into()));
}

// ---- logs written before #18 ----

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

// a v1 segment, byte for byte as the pre-#18 build wrote it
fn v1_segment(salt: u32, entries: &[(&str, Option<&str>)]) -> Vec<u8> {
    let mut out = b"YDBWAL01".to_vec();
    out.extend(salt.to_le_bytes());
    let crc = !crc_update(!0, &out);
    out.extend(crc.to_le_bytes());
    for &(key, value) in entries {
        let mut body = key.as_bytes().to_vec();
        body.extend(value.unwrap_or("").as_bytes());
        let mut head = Vec::new();
        head.extend((key.len() as u32).to_le_bytes());
        head.extend(value.map_or(u32::MAX, |v| v.len() as u32).to_le_bytes());
        head.extend(salted(salt, &body).to_le_bytes());
        out.extend(salted(salt, &head).to_le_bytes());
        out.extend(head);
        out.extend(body);
    }
    out
}

#[test]
fn a_v1_log_is_replayed_and_never_appended_to() {
    let rig = Rig::new(7);
    // a database the old build created and wrote to, then closed
    drop(rig.open());
    let seg0 = PathBuf::from(DIR).join("wal-000000.log");
    let old = v1_segment(
        0x1234_5678,
        &[("a", Some("1")), ("b", Some("2")), ("a", None)],
    );
    rig.mem.write_all(&seg0, &old).unwrap();

    let db = rig.open();
    assert_eq!(db.get("a").unwrap(), None);
    assert_eq!(db.get("b").unwrap(), Some("2".into()));
    db.put("c", "3").unwrap();
    assert_eq!(
        rig.mem.read_all(&seg0).unwrap(),
        old,
        "the v1 segment was appended to"
    );
    let seg1 = PathBuf::from(DIR).join("wal-000001.log");
    assert_eq!(&rig.mem.read_all(&seg1).unwrap()[..8], b"YDBWAL02");

    drop(db);
    rig.mem.crash();
    let db = rig.open();
    assert_eq!(db.get("b").unwrap(), Some("2".into()));
    assert_eq!(db.get("c").unwrap(), Some("3".into()));
    // and a flush retires both segments as usual
    db.flush().unwrap();
    assert_eq!(db.get("b").unwrap(), Some("2".into()));
}

// ---- measurement ----

// Real disk, real fsync. Run in release:
//   cargo test --release --test group_commit -- --ignored --nocapture
// Prints writers, writes/s, p50/p99 write latency (µs) and WAL fsyncs per write.
#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn group_commit_throughput() {
    let runs: usize = std::env::var("GC_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    println!("writers,run,writes,writes_per_s,p50_us,p99_us,fsyncs_per_write");
    for run in 0..runs {
        for writers in [1usize, 8, 64] {
            let dir = std::env::temp_dir().join(format!(
                "ydb-gc-bench-{}-{writers}-{run}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let hooks = Arc::new(Hooks::default());
            let env: EnvRef = Arc::new(HookEnv {
                inner: youdaheDB::env::std_env(),
                hooks: hooks.clone(),
            });
            let db = Engine::open_with_env(&env, dir.to_str().unwrap()).unwrap();
            let per = match writers {
                1 => 1000,
                8 => 400,
                _ => 100,
            };
            let base = hooks.started.load(SeqCst);
            let start = std::time::Instant::now();
            let lat: Vec<u128> = thread::scope(|s| {
                let hs: Vec<_> = (0..writers)
                    .map(|t| {
                        let db = db.clone();
                        s.spawn(move || {
                            let v = "x".repeat(100);
                            (0..per)
                                .map(|i| {
                                    let t0 = std::time::Instant::now();
                                    db.put(&format!("w{t:02}-{i:05}"), &v).unwrap();
                                    t0.elapsed().as_nanos()
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
            });
            let secs = start.elapsed().as_secs_f64();
            let syncs = hooks.started.load(SeqCst) - base;
            let mut lat = lat;
            lat.sort_unstable();
            let pct = |p: usize| lat[(lat.len() - 1) * p / 100] as f64 / 1000.0;
            println!(
                "{writers},{run},{},{:.0},{:.0},{:.0},{:.3}",
                lat.len(),
                lat.len() as f64 / secs,
                pct(50),
                pct(99),
                syncs as f64 / lat.len() as f64
            );
            drop(db);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
