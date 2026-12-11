#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! Background compaction (#17): merges run on their own thread without the
//! engine lock, at a configurable rate, give way to compact() and shutdown,
//! and flushes wait only once L0 reaches its stop trigger.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use common::{Rig, DIR};
use youdaheDB::env::Env;
use youdaheDB::Engine;

const VALUE: usize = 64 * 1024;
// a 4 MiB memtable fills after about 64 of these
const FILL: usize = 64;
// Options::default(): L0 merges at 4 tables, flushes wait at 12
const L0_TRIGGER: usize = 4;
const L0_STOP: usize = 12;

fn value(i: usize) -> String {
    format!("{i:06}{}", "v".repeat(VALUE - 6))
}

fn key(i: usize) -> String {
    format!("k{i:05}")
}

fn writer(
    db: &Engine,
    from: usize,
    to: usize,
    done: &Arc<AtomicUsize>,
) -> thread::JoinHandle<Result<(), String>> {
    let (db, done) = (db.clone(), done.clone());
    thread::spawn(move || {
        for i in from..to {
            db.put(&key(i), &value(i)).map_err(|e| e.to_string())?;
            done.fetch_add(1, SeqCst);
        }
        Ok(())
    })
}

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

// Like settle, but a pause before `min` (a slow CI runner) doesn't count as
// the stall: keeps waiting until the count has reached `min` or a minute passed.
fn settle_past(count: &AtomicUsize, min: usize, quiet: Duration) -> usize {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let n = settle(count, quiet);
        if n >= min || Instant::now() >= deadline {
            return n;
        }
    }
}

fn within<T: Send + 'static>(secs: u64, what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(f()));
    rx.recv_timeout(Duration::from_secs(secs))
        .unwrap_or_else(|_| panic!("{what} did not finish in {secs}s"))
}

fn sst_files(rig: &Rig) -> usize {
    rig.mem
        .read_dir(Path::new(DIR))
        .unwrap()
        .iter()
        .filter(|p| {
            let n = p.file_name().unwrap().to_str().unwrap();
            n.starts_with("sst-") && n.ends_with(".sst")
        })
        .count()
}

fn check_all(db: &Engine, n: usize) {
    for i in 0..n {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
}

// The point of #17: while a merge runs (held here as it opens its inputs),
// writes and flushes carry on. They stop only when L0 reaches its stop
// trigger, and resume once the merge is let go.
#[test]
fn writes_and_flushes_continue_during_a_merge_until_the_l0_stop() {
    let rig = Rig::new(1701);
    let db = rig.open();
    rig.hooks.sst_read.hold(true);
    let done = Arc::new(AtomicUsize::new(0));
    let total = (L0_STOP + 6) * FILL;
    let w = writer(&db, 0, total, &done);

    rig.hooks.sst_read.wait_started(1);
    let merging_at = done.load(SeqCst);
    let stalled = settle_past(&done, (L0_STOP - 1) * FILL, Duration::from_millis(400));
    // counted on the simulated disk, not through the engine: a merge that
    // held the engine lock would block that call instead of failing
    let tables = sst_files(&rig);
    // release before asserting, so a failure fails instead of hanging
    rig.hooks.sst_read.hold(false);
    assert!(
        merging_at <= (L0_TRIGGER + 3) * FILL,
        "the merge started late, at {merging_at} writes"
    );
    assert!(
        stalled >= (L0_STOP - 1) * FILL,
        "writes stopped at {stalled} while a merge ran: they waited on it"
    );
    assert!(stalled < total, "the L0 stop never held writes back");
    assert!(
        (L0_STOP..=L0_STOP + 1).contains(&tables),
        "{tables} tables at the stop"
    );

    within(120, "writer", move || w.join().unwrap()).unwrap();
    db.wait_for_background();
    assert!(db.stats().unwrap().compactions >= 1);
    assert_eq!(sst_files(&rig), db.sstable_count().unwrap(), "stray tables");
    check_all(&db, total);
}

// A rate limit slows compaction, it doesn't stop it: with compaction crawling
// at 1 byte/s, writes pile up to the L0 stop, and lifting the limit releases
// them (the flush thread re-requests compaction instead of waiting forever).
#[test]
fn a_crawling_compaction_holds_writes_at_the_stop_and_lifting_the_limit_frees_them() {
    let rig = Rig::new(1702);
    let db = rig.open();
    db.set_compaction_rate(1);
    assert_eq!(db.compaction_rate(), 1);
    let done = Arc::new(AtomicUsize::new(0));
    let total = (L0_STOP + 6) * FILL;
    let w = writer(&db, 0, total, &done);
    let stalled = settle_past(&done, (L0_STOP - 1) * FILL, Duration::from_millis(500));
    assert!(
        stalled >= (L0_STOP - 1) * FILL,
        "stalled early at {stalled}"
    );
    assert!(stalled < total, "a 1 byte/s compaction kept up");
    assert_eq!(db.stats().unwrap().compactions, 0);

    db.set_compaction_rate(0);
    within(120, "writer after lifting the limit", move || {
        w.join().unwrap()
    })
    .unwrap();
    db.wait_for_background();
    assert!(db.stats().unwrap().compactions >= 1);
    check_all(&db, total);
}

// compact() doesn't wait behind a throttled background job: the job gives
// way at its next entry and deletes what it wrote, compact() runs
// unthrottled, and background compaction works again afterwards.
#[test]
fn compact_preempts_a_throttled_background_job() {
    let rig = Rig::new(1703);
    let db = rig.open();
    db.set_compaction_rate(1);
    let n = (L0_TRIGGER + 1) * FILL;
    for i in 0..n {
        db.put(&key(i), &value(i)).unwrap();
    }
    db.flush().unwrap();
    let before = db.sstable_count().unwrap();
    assert!(before > L0_TRIGGER, "{before} tables");
    let d = db.clone();
    within(60, "compact() behind a throttled job", move || d.compact()).unwrap();
    assert_eq!(
        db.stats().unwrap().compactions,
        1,
        "only compact() committed"
    );
    // the cancelled job left nothing: every table file is a live table
    assert_eq!(sst_files(&rig), db.sstable_count().unwrap());

    db.set_compaction_rate(0);
    for i in n..n + (L0_TRIGGER + 1) * FILL {
        db.put(&key(i), &value(i)).unwrap();
    }
    db.wait_for_background();
    assert!(db.stats().unwrap().compactions >= 2);
    check_all(&db, n + (L0_TRIGGER + 1) * FILL);
}

// Dropping the engine mid-merge cancels the merge: drop returns, the
// half-written outputs are deleted, and the inputs are intact.
#[test]
fn drop_cancels_a_merge_and_leaves_no_outputs() {
    let rig = Rig::new(1704);
    let db = rig.open();
    rig.hooks.sst_read.hold(true);
    let n = L0_TRIGGER * FILL + 4;
    for i in 0..n {
        db.put(&key(i), &value(i)).unwrap();
    }
    rig.hooks.sst_read.wait_started(1);
    let tables = db.sstable_count().unwrap();
    let dropping = thread::spawn(move || drop(db));
    thread::sleep(Duration::from_millis(100));
    rig.hooks.sst_read.hold(false);
    within(30, "drop mid-merge", move || dropping.join().unwrap());

    assert_eq!(sst_files(&rig), tables, "a cancelled merge left outputs");
    let db = rig.open();
    check_all(&db, n);
}

// A crash mid-merge loses nothing, and the merge's thread from before the
// crash can't touch the recovered files.
#[test]
fn a_crash_mid_merge_loses_nothing() {
    let rig = Rig::new(1705);
    let old = rig.open();
    rig.hooks.sst_read.hold(true);
    let n = L0_TRIGGER * FILL + 4;
    for i in 0..n {
        old.put(&key(i), &value(i)).unwrap();
    }
    rig.hooks.sst_read.wait_started(1);
    rig.mem.crash();
    rig.hooks.sst_read.hold(false);
    let db = Engine::open_with_env(&rig.env, DIR).unwrap();
    within(30, "dropping the pre-crash engine", move || drop(old));
    check_all(&db, n);
    db.wait_for_background();
    check_all(&db, n);
    drop(db);
    let db = rig.open();
    check_all(&db, n);
}

// A failing compaction pauses until reopen, and L0 then grows past its stop
// instead of stopping every write. Reopen compacts again.
#[test]
fn a_failing_compaction_pauses_without_stopping_writes() {
    let rig = Rig::new(1706);
    let db = rig.open();
    rig.hooks.sst_read.fail.store(true, SeqCst);
    let total = (L0_STOP + 4) * FILL;
    let done = Arc::new(AtomicUsize::new(0));
    let w = writer(&db, 0, total, &done);
    within(120, "writes with compaction failing", move || {
        w.join().unwrap()
    })
    .unwrap();
    db.wait_for_background();
    assert!(db.sstable_count().unwrap() > L0_STOP);
    assert_eq!(db.stats().unwrap().compactions, 0);
    drop(db);

    rig.hooks.sst_read.fail.store(false, SeqCst);
    let db = rig.open();
    db.wait_for_background();
    assert!(
        db.stats().unwrap().compactions >= 1,
        "reopen didn't compact"
    );
    assert_eq!(sst_files(&rig), db.sstable_count().unwrap());
    check_all(&db, total);
}

// Flushes and compactions commit side by side many times: every flush's
// table id is re-checked against the compactions' edits (a stale id would
// fail the flush and then every write).
#[test]
fn many_writers_through_flushes_and_compactions_never_fail_a_write() {
    let rig = Rig::new(1707);
    let db = rig.open();
    let per = 3 * FILL;
    let done = Arc::new(AtomicUsize::new(0));
    let writers: Vec<_> = (0..8)
        .map(|t| writer(&db, t * per, (t + 1) * per, &done))
        .collect();
    within(300, "writers", move || {
        for w in writers {
            w.join().unwrap().unwrap();
        }
    });
    db.wait_for_background();
    let stats = db.stats().unwrap();
    assert!(stats.compactions >= 2, "{stats:?}");
    check_all(&db, 8 * per);
    drop(db);
    let db = rig.open();
    check_all(&db, 8 * per);
}

// A compaction commit whose MANIFEST append fails after writing (fsync
// failed) must keep its outputs: the record may be on disk, and reopen then
// lists them. Deleting them would leave a database that can't open.
#[test]
fn a_compaction_commit_that_fails_after_writing_keeps_its_outputs() {
    let rig = Rig::new(1708);
    let db = rig.open();
    rig.hooks.sst_read.hold(true);
    let n = L0_TRIGGER * FILL + 4;
    for i in 0..n {
        db.put(&key(i), &value(i)).unwrap();
    }
    rig.hooks.sst_read.wait_started(1);
    rig.hooks.manifest_sync_fail.store(true, SeqCst);
    rig.hooks.sst_read.hold(false);
    db.wait_for_background();
    rig.hooks.manifest_sync_fail.store(false, SeqCst);
    assert_eq!(db.stats().unwrap().compactions, 0, "the commit didn't fail");
    drop(db);
    let db = Engine::open_with_env(&rig.env, DIR).expect("reopen after a failed commit");
    check_all(&db, n);
}
