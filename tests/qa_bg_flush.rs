#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! QA for the background flush thread (#16): lost wakeups against explicit
//! flush()/compact(), batches bigger than the memtable while a flush is held,
//! dropping clones while writers wait for room, fail/panic/recover/crash
//! against a model, clones dropped from many threads, the memory bound with
//! near-16 MiB batches, and the MemEnv crash fence with real engine work.
//!
//! Every hold or fault is released by a guard on drop, and every wait that
//! could hang runs under a deadline, so a broken engine fails these tests
//! rather than hanging them.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use common::{Hooks, Rig, DIR};
use youdaheDB::{Engine, WriteBatch};

const VALUE: usize = 64 * 1024;
// a 4 MiB memtable fills after about 64 of these
const FILL: usize = 64;
const MEMTABLE: usize = 4 * 1024 * 1024;
const MAX_BATCH_BODY: usize = 16 * 1024 * 1024;

fn value(i: usize) -> String {
    format!("{i:06}{}", "v".repeat(VALUE - 6))
}

fn key(i: usize) -> String {
    format!("k{i:06}")
}

fn within<T: Send + 'static>(secs: u64, what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(v) => v,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("{what} did not finish in {secs}s"),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("{what} panicked"),
    }
}

// waits until `count` stops moving for `quiet`, and returns it
fn settle(count: &AtomicUsize, quiet: Duration) -> usize {
    let mut last = count.load(SeqCst);
    let mut since = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(10));
        let now = count.load(SeqCst);
        if now != last {
            last = now;
            since = Instant::now();
        } else if since.elapsed() >= quiet {
            return now;
        }
    }
}

// Releases every hold and fault when dropped, including during a panic, so
// a failed assertion never leaves a thread stuck in a held fsync.
struct Release(Arc<Hooks>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.sst.fail.store(false, SeqCst);
        self.0.sst.panic_once.store(false, SeqCst);
        self.0.sst.hold(false);
        self.0.hold(false);
    }
}

fn release(rig: &Rig) -> Release {
    Release(rig.hooks.clone())
}

// sst fsyncs started, waited for under a deadline
fn wait_sst_started(rig: &Rig, n: usize, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while rig.hooks.sst.started.load(SeqCst) < n {
        assert!(Instant::now() < deadline, "no table fsync #{n} in {secs}s");
        thread::sleep(Duration::from_millis(2));
    }
}

fn wait_bg(db: &Engine, secs: u64) {
    let db = db.clone();
    within(secs, "wait_for_background", move || {
        db.wait_for_background()
    });
}

fn reopen_within(rig: &Rig, secs: u64) -> Engine {
    let env = rig.env.clone();
    within(secs, "reopen", move || {
        Engine::open_with_env(&env, DIR).expect("reopen")
    })
}

// ---------------------------------------------------------------------------
// 1. Lost wakeups: many writers filling memtables while another thread keeps
//    calling flush(), compact() and wait_for_background(). A lost wakeup
//    leaves writers waiting for room forever; the deadline catches it.
// ---------------------------------------------------------------------------
#[test]
fn qa16_writers_racing_explicit_flush_and_compact_never_hang_or_lose_writes() {
    let rig = Rig::new(16_001);
    let db = rig.open();
    let writers = 8;
    let per = 96;
    let stop = Arc::new(AtomicBool::new(false));
    let acked = Arc::new(AtomicUsize::new(0));

    let racer = {
        let (db, stop) = (db.clone(), stop.clone());
        thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(SeqCst) {
                match n % 3 {
                    0 => db.flush().expect("explicit flush"),
                    1 => db.compact().expect("compact"),
                    _ => db.wait_for_background(),
                }
                n += 1;
            }
            n
        })
    };
    let hs: Vec<_> = (0..writers)
        .map(|t| {
            let (db, acked) = (db.clone(), acked.clone());
            thread::spawn(move || {
                for i in t * per..(t + 1) * per {
                    if i % 7 == 3 {
                        let mut b = WriteBatch::new();
                        b.put(&key(i), &value(i)).put(&format!("b{i}"), "x");
                        db.write(b).map_err(|e| format!("{i}: {e}"))?;
                    } else {
                        db.put(&key(i), &value(i))
                            .map_err(|e| format!("{i}: {e}"))?;
                    }
                    acked.fetch_add(1, SeqCst);
                }
                Ok::<(), String>(())
            })
        })
        .collect();
    let results = within(180, "writers racing flush/compact", move || {
        hs.into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    stop.store(true, SeqCst);
    let rounds = within(60, "racer", move || racer.join().unwrap());
    for r in results {
        r.unwrap();
    }
    assert!(rounds > 0);
    wait_bg(&db, 60);
    let s = db.stats().unwrap();
    assert!(s.flushes >= 8, "{s:?}");
    for i in 0..writers * per {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
    // every acknowledged write survives a power loss
    rig.mem.crash();
    let db2 = reopen_within(&rig, 30);
    within(30, "drop pre-crash engine", move || drop(db));
    for i in 0..writers * per {
        assert_eq!(db2.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
        if i % 7 == 3 {
            assert_eq!(db2.get(&format!("b{i}")).unwrap().as_deref(), Some("x"));
        }
    }
}

// Small values so groups are many and short; the flush thread cycles fast.
#[test]
fn qa16_many_small_writers_with_flush_loop_finish_under_deadline() {
    let rig = Rig::new(16_002);
    let db = rig.open();
    let stop = Arc::new(AtomicBool::new(false));
    let racer = {
        let (db, stop) = (db.clone(), stop.clone());
        thread::spawn(move || {
            while !stop.load(SeqCst) {
                db.flush().unwrap();
                thread::yield_now();
            }
        })
    };
    let hs: Vec<_> = (0..16)
        .map(|t| {
            let db = db.clone();
            thread::spawn(move || {
                let v = "s".repeat(8 * 1024);
                for i in 0..400 {
                    db.put(&format!("t{t:02}-{i:04}"), &v).unwrap();
                }
            })
        })
        .collect();
    within(180, "small writers", move || {
        for h in hs {
            h.join().unwrap();
        }
    });
    stop.store(true, SeqCst);
    within(60, "flush loop", move || racer.join().unwrap());
    // ~10 s locally: since #17 this also drains the compaction backlog of
    // ~50 MB of tiny overlapping tables. A guard against a hang, not a
    // speed test, so CI runners several times slower get room.
    wait_bg(&db, 120);
    let n = db.scan().unwrap().iter().unwrap().count();
    assert_eq!(n, 16 * 400);
}

// ---------------------------------------------------------------------------
// 2 + 6. Batches bigger than the memtable while the flush is held, and the
//    memory bound: active + frozen <= 2 x (capacity + one batch).
// ---------------------------------------------------------------------------
fn big_batch(n: usize) -> (WriteBatch, Vec<String>) {
    // four entries near the 4 MiB value limit: a log frame just under 16 MiB
    let v = MEMTABLE - 64;
    let mut b = WriteBatch::new();
    let mut keys = vec![];
    for j in 0..4 {
        let k = format!("big{n:02}-{j}");
        b.put(&k, &format!("{n:02}{j}{}", "B".repeat(v - 3)));
        keys.push(k);
    }
    (b, keys)
}

#[test]
fn qa16_near_16mib_batches_with_a_held_flush_stay_within_the_memory_bound() {
    let rig = Rig::new(16_003);
    let _release = release(&rig);
    let db = rig.open();
    rig.hooks.sst.hold(true);
    let batch_bytes: usize = 4 * (MEMTABLE - 64 + 7);
    assert!(batch_bytes <= MAX_BATCH_BODY);

    let acked = Arc::new(AtomicUsize::new(0));
    let total = 5;
    let hs: Vec<_> = (0..total)
        .map(|n| {
            let (db, acked) = (db.clone(), acked.clone());
            thread::spawn(move || {
                let (b, _) = big_batch(n);
                db.write(b).map_err(|e| e.to_string())?;
                acked.fetch_add(1, SeqCst);
                Ok::<(), String>(())
            })
        })
        .collect();
    wait_sst_started(&rig, 1, 60);
    let held = settle(&acked, Duration::from_millis(500));
    let tables = db.sstable_count().unwrap();
    // reads see both acked batches (active + frozen) while the flush is held
    let visible = (0..total)
        .filter(|&n| db.get(&format!("big{n:02}-0")).unwrap().is_some())
        .count();
    rig.hooks.sst.hold(false);

    // bound: memtable bytes in active + frozen <= 2 x (capacity + batch)
    let bound = 2 * (MEMTABLE + batch_bytes);
    assert!(
        held * batch_bytes <= bound,
        "{held} batches of {batch_bytes} bytes acked with the flush held (bound {bound})"
    );
    assert!(held >= 1, "no batch got through before the held flush");
    assert_eq!(tables, 0);
    // a batch is readable a moment before its writer's write() returns, so
    // more can be visible than acked, never fewer; and never past the bound
    assert!(
        visible >= held,
        "acked batches not all readable during the hold: {visible} of {held}"
    );
    assert!(
        visible * batch_bytes <= bound,
        "{visible} batches visible (bound {bound})"
    );

    let results = within(120, "batch writers after release", move || {
        hs.into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    for r in results {
        r.unwrap();
    }
    wait_bg(&db, 60);
    for n in 0..total {
        let (_, keys) = big_batch(n);
        for (j, k) in keys.iter().enumerate() {
            let got = db.get(k).unwrap().expect("batch entry missing");
            assert!(got.starts_with(&format!("{n:02}{j}")), "{k}");
        }
    }
    rig.mem.crash();
    let db2 = reopen_within(&rig, 60);
    within(30, "drop pre-crash engine", move || drop(db));
    for n in 0..total {
        let (_, keys) = big_batch(n);
        for k in &keys {
            assert!(db2.get(k).unwrap().is_some(), "{k} lost after crash");
        }
    }
}

// One writer sending batches bigger than the memtable back to back with the
// flush held: exactly two land (one frozen, one active), the third waits.
#[test]
fn qa16_sequential_oversized_batches_stop_at_two_with_the_flush_held() {
    let rig = Rig::new(16_004);
    let _release = release(&rig);
    let db = rig.open();
    rig.hooks.sst.hold(true);
    let acked = Arc::new(AtomicUsize::new(0));
    let w = {
        let (db, acked) = (db.clone(), acked.clone());
        thread::spawn(move || {
            for n in 0..4 {
                // 8 MiB: twice the memtable, half the batch cap
                let mut b = WriteBatch::new();
                for j in 0..2 {
                    b.put(&format!("ov{n}-{j}"), &"O".repeat(MEMTABLE - 64));
                }
                db.write(b).map_err(|e| e.to_string())?;
                acked.fetch_add(1, SeqCst);
            }
            Ok::<(), String>(())
        })
    };
    wait_sst_started(&rig, 1, 60);
    // the second batch goes into the fresh memtable while the first flush is
    // held; 8 MiB batches are slow in debug builds, so wait for it under a
    // deadline before checking that a third does not follow
    let deadline = Instant::now() + Duration::from_secs(30);
    while acked.load(SeqCst) < 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let held = settle(&acked, Duration::from_millis(1000));
    // a scan must see whole batches only, active and frozen together
    let scanned: Vec<String> = db
        .scan_prefix("ov")
        .unwrap()
        .iter()
        .unwrap()
        .map(|r| r.unwrap().0)
        .collect();
    rig.hooks.sst.hold(false);
    assert_eq!(held, 2, "batches acked with the flush held");
    assert_eq!(scanned.len(), 2 * held, "{scanned:?}");
    within(60, "writer", move || w.join().unwrap()).unwrap();
    wait_bg(&db, 60);
    assert_eq!(db.scan_prefix("ov").unwrap().iter().unwrap().count(), 8);
}

// ---------------------------------------------------------------------------
// 3. Dropping clones while writers are blocked waiting for room.
// ---------------------------------------------------------------------------
fn blocked_writers(
    db: &Engine,
    n: usize,
    acked: &Arc<AtomicUsize>,
) -> Vec<thread::JoinHandle<Result<(), String>>> {
    (0..n)
        .map(|t| {
            let (db, acked) = (db.clone(), acked.clone());
            thread::spawn(move || {
                for i in t * 1000..t * 1000 + 3 * FILL {
                    db.put(&key(i), &value(i)).map_err(|e| e.to_string())?;
                    acked.fetch_add(1, SeqCst);
                }
                Ok(())
            })
        })
        .collect()
}

#[test]
fn qa16_dropping_the_main_clone_while_writers_wait_for_room_then_release() {
    let rig = Rig::new(16_005);
    let _release = release(&rig);
    let db = rig.open();
    rig.hooks.sst.hold(true);
    let acked = Arc::new(AtomicUsize::new(0));
    let ws = blocked_writers(&db, 4, &acked);
    wait_sst_started(&rig, 1, 60);
    let held = settle(&acked, Duration::from_millis(400));
    assert!(held < 4 * 3 * FILL, "writers never blocked");
    // not the last clone: must return at once even with the flush held
    within(5, "dropping a clone while writers wait", move || drop(db));
    rig.hooks.sst.hold(false);
    let results = within(120, "writers after release", move || {
        ws.into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    for r in results {
        r.unwrap();
    }
    // the last clone went away on a writer thread; the directory is free
    let db = reopen_within(&rig, 30);
    for t in 0..4 {
        for i in t * 1000..t * 1000 + 3 * FILL {
            assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
        }
    }
}

// Writers blocked on a held flush, then the flush fails: every writer must
// come back (completing or with an error), never hang, and the final drop
// returns.
#[test]
fn qa16_writers_waiting_for_room_get_an_error_when_the_held_flush_fails() {
    let rig = Rig::new(16_006);
    let _release = release(&rig);
    let db = rig.open();
    rig.hooks.sst.hold(true);
    let acked = Arc::new(AtomicUsize::new(0));
    let ws = blocked_writers(&db, 4, &acked);
    wait_sst_started(&rig, 1, 60);
    settle(&acked, Duration::from_millis(400));
    rig.hooks.sst.fail.store(true, SeqCst);
    rig.hooks.sst.hold(false);
    let results = within(60, "writers after the held flush failed", move || {
        ws.into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    let errors = results.iter().filter(|r| r.is_err()).count();
    assert!(errors > 0, "no writer saw the failed flush: {results:?}");
    let n = acked.load(SeqCst);
    within(30, "last drop with flushes failing", move || drop(db));
    rig.hooks.sst.fail.store(false, SeqCst);
    let db = reopen_within(&rig, 30);
    let mut present = 0;
    for t in 0..4 {
        for i in t * 1000..t * 1000 + 3 * FILL {
            if db.get(&key(i)).unwrap().is_some() {
                present += 1;
            }
        }
    }
    assert!(present >= n, "{present} present < {n} acked");
}

// The last clone dropped while the background flush is held mid-fsync: drop
// waits for the flush, then returns once it is released; reopen works.
#[test]
fn qa16_last_drop_during_a_held_flush_returns_after_release() {
    let rig = Rig::new(16_007);
    let _release = release(&rig);
    let db = rig.open();
    rig.hooks.sst.hold(true);
    for i in 0..FILL + 2 {
        db.put(&key(i), &value(i)).unwrap();
    }
    wait_sst_started(&rig, 1, 30);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        drop(db);
        let _ = tx.send(());
    });
    // it may or may not wait for the in-flight flush; either way it must end
    thread::sleep(Duration::from_millis(200));
    rig.hooks.sst.hold(false);
    rx.recv_timeout(Duration::from_secs(30))
        .expect("last drop hung after the flush was released");
    let db = reopen_within(&rig, 30);
    for i in 0..FILL + 2 {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
}

// ---------------------------------------------------------------------------
// 4. Fail / panic, recover with flush(), crash and reopen, against a model.
// ---------------------------------------------------------------------------
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> usize {
        (self.next() % n) as usize
    }
}

// model: key -> allowed values (one when certain; two after an error, when
// the write's outcome is unknown until reopen)
type Model = BTreeMap<String, BTreeSet<Option<String>>>;

fn check(db: &Engine, model: &mut Model, when: &str) {
    for (k, allowed) in model.iter_mut() {
        let got = db.get(k).unwrap();
        assert!(
            allowed.contains(&got),
            "{when}: {k} = {:?}, allowed {:?}",
            got.as_ref().map(|v| &v[..v.len().min(12)]),
            allowed
                .iter()
                .map(|v| v.as_ref().map(|v| v[..v.len().min(12)].to_string()))
                .collect::<Vec<_>>()
        );
        // whatever it reads now is what it is from here on
        *allowed = BTreeSet::from([got]);
    }
}

fn mval(round: usize, i: usize) -> String {
    format!("r{round:03}i{i:04}{}", "m".repeat(32 * 1024))
}

#[test]
fn qa16_fail_panic_recover_crash_reopen_matches_a_model() {
    let rig = Rig::new(16_008);
    let _release = release(&rig);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut model: Model = BTreeMap::new();
    let mut db = rig.open();
    let keys = 300;
    for round in 0..14 {
        match rng.below(3) {
            0 => {}
            1 => rig.hooks.sst.fail.store(true, SeqCst),
            _ => rig.hooks.sst.panic_once.store(true, SeqCst),
        }
        let mut errors = 0;
        for i in 0..rng.below(250) + 50 {
            let k = format!("m{:04}", rng.below(keys));
            let (res, new) = match rng.below(10) {
                0 => (db.delete(&k), vec![(k.clone(), None)]),
                1 => {
                    let k2 = format!("m{:04}", rng.below(keys));
                    let (v1, v2) = (mval(round, i), mval(round, i + 5000));
                    let mut b = WriteBatch::new();
                    b.put(&k, &v1).put(&k2, &v2);
                    let mut new = vec![(k.clone(), Some(v1))];
                    new.push((k2, Some(v2)));
                    (db.write(b), new)
                }
                _ => {
                    let v = mval(round, i);
                    (db.put(&k, &v), vec![(k.clone(), Some(v))])
                }
            };
            match res {
                Ok(()) => {
                    // later entries in a batch win over earlier ones
                    for (k, v) in new {
                        model.insert(k, BTreeSet::from([v]));
                    }
                }
                Err(_) => {
                    errors += 1;
                    for (k, v) in new {
                        model
                            .entry(k)
                            .or_insert_with(|| BTreeSet::from([None]))
                            .insert(v);
                    }
                }
            }
        }
        // the live engine never shows anything outside the model
        wait_bg(&db, 60);
        check(
            &db,
            &mut model,
            &format!("round {round} live ({errors} errors)"),
        );

        // recover: faults off, explicit flush retries what failed
        rig.hooks.sst.fail.store(false, SeqCst);
        rig.hooks.sst.panic_once.store(false, SeqCst);
        if rng.below(2) == 0 {
            let d = db.clone();
            within(60, "recovering flush", move || d.flush())
                .unwrap_or_else(|e| panic!("round {round}: flush after faults off: {e}"));
            let d = db.clone();
            within(60, "write after recovery", move || d.put("alive", "yes")).unwrap();
            model.insert("alive".into(), BTreeSet::from([Some("yes".into())]));
        }

        match rng.below(3) {
            0 => {
                // power loss: every acked write must survive
                rig.mem.crash();
                let fresh = reopen_within(&rig, 60);
                let old = std::mem::replace(&mut db, fresh);
                within(30, "drop pre-crash engine", move || drop(old));
                check(&db, &mut model, &format!("round {round} after crash"));
            }
            1 => {
                let old = db;
                within(60, "clean drop", move || drop(old));
                db = reopen_within(&rig, 60);
                check(&db, &mut model, &format!("round {round} after reopen"));
            }
            _ => {}
        }
    }
    let d = db.clone();
    within(60, "final flush", move || d.flush()).unwrap();
    rig.mem.crash();
    let fresh = reopen_within(&rig, 60);
    within(30, "drop pre-crash engine", move || drop(db));
    check(&fresh, &mut model, "final crash");
}

// A panic in the flush thread, then immediately a crash: nothing acked lost,
// and the recovered engine flushes normally.
#[test]
fn qa16_panic_then_crash_without_recovery_keeps_every_acked_write() {
    let rig = Rig::new(16_009);
    let _release = release(&rig);
    let db = rig.open();
    rig.hooks.sst.panic_once.store(true, SeqCst);
    let mut acked = 0;
    for i in 0..4 * FILL {
        let d = db.clone();
        let r = within(30, "put after a flush panic", move || {
            d.put(&key(i), &value(i))
        });
        if r.is_err() {
            break;
        }
        acked += 1;
    }
    assert!((FILL..4 * FILL).contains(&acked), "acked {acked}");
    rig.mem.crash();
    let db2 = reopen_within(&rig, 60);
    within(30, "drop pre-crash engine", move || drop(db));
    for i in 0..acked {
        assert_eq!(db2.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
    for i in 10_000..10_000 + 2 * FILL {
        db2.put(&key(i), &value(i)).unwrap();
    }
    wait_bg(&db2, 60);
    assert!(db2.sstable_count().unwrap() >= 1);
}

// ---------------------------------------------------------------------------
// 5. Clones dropped from many threads at once. The directory must be free
//    the moment the last drop returns, whichever thread it was.
// ---------------------------------------------------------------------------
#[test]
fn qa16_clones_dropped_concurrently_release_the_directory() {
    let rig = Rig::new(16_010);
    for round in 0..12 {
        let db = reopen_within(&rig, 30);
        let n = 12;
        let barrier = Arc::new(Barrier::new(n + 1));
        let hs: Vec<_> = (0..n)
            .map(|t| {
                let (db, barrier) = (db.clone(), barrier.clone());
                thread::spawn(move || {
                    for i in 0..8 {
                        let k = round * 100_000 + t * 1000 + i;
                        db.put(&key(k), &value(k)).unwrap();
                    }
                    barrier.wait();
                    drop(db);
                })
            })
            .collect();
        barrier.wait();
        drop(db);
        within(30, "concurrent clone drops", move || {
            for h in hs {
                h.join().unwrap();
            }
        });
        // last drop returned on some thread: open must succeed right away
        let env = rig.env.clone();
        let db = within(5, "open right after the last drop", move || {
            Engine::open_with_env(&env, DIR)
        })
        .unwrap_or_else(|e| panic!("round {round}: directory still locked: {e}"));
        for t in 0..n {
            for i in 0..8 {
                let k = round * 100_000 + t * 1000 + i;
                assert_eq!(db.get(&key(k)).unwrap(), Some(value(k)), "{}", key(k));
            }
        }
        drop(db);
    }
}

// ---------------------------------------------------------------------------
// 7. Crash fence with real engine work: a flush thread from before the crash,
//    held mid-fsync, is released after the new engine has flushed and
//    compacted. It must not change a single file in the recovered namespace.
// ---------------------------------------------------------------------------
#[test]
fn qa16_zombie_flush_thread_cannot_touch_a_recovered_engine_doing_real_work() {
    let rig = Rig::new(16_011);
    let _release = release(&rig);
    let old = rig.open();
    // two tables on disk already, so the zombie's finish_flush would have
    // segments to delete and its compaction tables to merge
    for i in 0..2 * FILL + 4 {
        old.put(&key(i), &value(i)).unwrap();
    }
    wait_bg(&old, 60);
    old.flush().unwrap();
    let before_tables = old.sstable_count().unwrap();
    assert!(before_tables >= 2);
    let started = rig.hooks.sst.started.load(SeqCst);
    rig.hooks.sst.hold(true);
    for i in 1000..1000 + FILL + 4 {
        old.put(&key(i), &value(i)).unwrap();
    }
    wait_sst_started(&rig, started + 1, 30);

    rig.mem.crash();
    // released now, so the zombie races the new engine as it opens, writes,
    // flushes and compacts (the next test keeps it parked until after)
    rig.hooks.sst.hold(false);
    let db = reopen_within(&rig, 60);
    let mut model: BTreeMap<String, String> = BTreeMap::new();
    for i in (0..2 * FILL + 4).chain(1000..1000 + FILL + 4) {
        model.insert(key(i), value(i));
    }
    for i in 5000..5000 + 2 * FILL {
        db.put(&key(i), &value(i)).unwrap();
        model.insert(key(i), value(i));
    }
    db.delete(&key(3)).unwrap();
    model.remove(&key(3));
    wait_bg(&db, 60);
    db.flush().unwrap();
    db.compact().unwrap();
    wait_bg(&db, 60);
    let image = rig.mem.image();
    let tables = db.sstable_count().unwrap();

    // drop the old engine (its shutdown attempt runs on the fenced thread)
    within(30, "dropping the pre-crash engine", move || drop(old));
    assert_same_image(
        &image,
        &rig.mem.image(),
        "the pre-crash flush thread changed the recovered directory",
    );
    assert_eq!(db.sstable_count().unwrap(), tables);
    for (k, v) in &model {
        assert_eq!(db.get(k).unwrap().as_ref(), Some(v), "{k}");
    }
    assert_eq!(db.get(&key(3)).unwrap(), None);

    // and the new engine's state survives its own crash
    rig.mem.crash();
    let db2 = reopen_within(&rig, 60);
    within(30, "drop", move || drop(db));
    for (k, v) in &model {
        assert_eq!(db2.get(k).unwrap().as_ref(), Some(v), "{k} after 2nd crash");
    }
    assert_eq!(db2.get(&key(3)).unwrap(), None);
}

// Same, but the zombie stays parked until the new engine has opened, and is
// let go while the new engine is idle: any file change in that window can
// only come from the pre-crash flush thread.
#[test]
fn qa16_zombie_released_after_the_new_engine_opens_changes_nothing() {
    let rig = Rig::new(16_012);
    let _release = release(&rig);
    let old = rig.open();
    for i in 0..FILL + 4 {
        old.put(&key(i), &value(i)).unwrap();
    }
    wait_bg(&old, 60);
    let started = rig.hooks.sst.started.load(SeqCst);
    rig.hooks.sst.hold(true);
    for i in 1000..1000 + FILL + 4 {
        old.put(&key(i), &value(i)).unwrap();
    }
    wait_sst_started(&rig, started + 1, 30);
    rig.mem.crash();
    // opening replays a full memtable but must not flush it (the hold is
    // global: a table fsync here would park the new engine too)
    let db = reopen_within(&rig, 60);
    assert_eq!(rig.hooks.sst.started.load(SeqCst), started + 1);
    let image = rig.mem.image();
    // the zombie now runs finish_flush, compaction and its shutdown attempt
    // against the recovered namespace
    rig.hooks.sst.hold(false);
    within(30, "dropping the pre-crash engine", move || drop(old));
    assert_same_image(
        &image,
        &rig.mem.image(),
        "zombie changed the recovered files",
    );

    for i in 5000..5010 {
        db.put(&key(i), "small").unwrap();
    }
    db.delete(&key(2)).unwrap();
    wait_bg(&db, 60);
    db.flush().unwrap();
    for i in (0..FILL + 4).chain(1000..1000 + FILL + 4) {
        if i == 2 {
            assert_eq!(db.get(&key(i)).unwrap(), None);
        } else {
            assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
        }
    }
    rig.mem.crash();
    let db2 = reopen_within(&rig, 60);
    within(30, "drop", move || drop(db));
    assert_eq!(db2.get(&key(5003)).unwrap().as_deref(), Some("small"));
    assert_eq!(db2.get(&key(2)).unwrap(), None);
    assert_eq!(db2.get(&key(1001)).unwrap(), Some(value(1001)));
}

type Image = BTreeMap<std::path::PathBuf, Vec<u8>>;

// compares two MemEnv images, naming only the paths that differ
fn assert_same_image(before: &Image, after: &Image, what: &str) {
    let mut diff = vec![];
    for (p, b) in before {
        match after.get(p) {
            None => diff.push(format!("removed {}", p.display())),
            Some(a) if a != b => diff.push(format!(
                "changed {} ({} -> {} bytes)",
                p.display(),
                b.len(),
                a.len()
            )),
            _ => {}
        }
    }
    for p in after.keys().filter(|p| !before.contains_key(*p)) {
        diff.push(format!("added {}", p.display()));
    }
    assert!(diff.is_empty(), "{what}: {diff:?}");
}

// ---------------------------------------------------------------------------
// Extras
// ---------------------------------------------------------------------------

// wait_for_background must return when flushes keep failing.
#[test]
fn qa16_wait_for_background_returns_while_flushes_fail() {
    let rig = Rig::new(16_013);
    let _release = release(&rig);
    let db = rig.open();
    rig.hooks.sst.fail.store(true, SeqCst);
    for i in 0..3 * FILL {
        let d = db.clone();
        if within(30, "put", move || d.put(&key(i), &value(i))).is_err() {
            break;
        }
    }
    wait_bg(&db, 10);
    rig.hooks.sst.fail.store(false, SeqCst);
    let d = db.clone();
    within(60, "flush", move || d.flush()).unwrap();
    wait_bg(&db, 10);
}

// Explicit flush() and compact() called while the background flush is held
// in its fsync: they wait their turn and finish once released.
#[test]
fn qa16_explicit_flush_and_compact_during_a_held_background_flush() {
    let rig = Rig::new(16_014);
    let _release = release(&rig);
    let db = rig.open();
    for i in 0..FILL + 2 {
        db.put(&key(i), &value(i)).unwrap();
    }
    wait_bg(&db, 60);
    let started = rig.hooks.sst.started.load(SeqCst);
    rig.hooks.sst.hold(true);
    for i in 100..100 + FILL + 2 {
        db.put(&key(i), &value(i)).unwrap();
    }
    wait_sst_started(&rig, started + 1, 30);
    let (f, c) = (db.clone(), db.clone());
    let fh = thread::spawn(move || f.flush());
    let ch = thread::spawn(move || c.compact());
    // a get during the held flush still answers from the frozen memtable
    assert_eq!(db.get(&key(100)).unwrap(), Some(value(100)));
    thread::sleep(Duration::from_millis(100));
    rig.hooks.sst.hold(false);
    within(60, "explicit flush", move || fh.join().unwrap()).unwrap();
    within(60, "compact", move || ch.join().unwrap()).unwrap();
    wait_bg(&db, 30);
    for i in (0..FILL + 2).chain(100..100 + FILL + 2) {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
}
