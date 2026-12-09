#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! Background flush (#16): a write that fills the memtable hands it to the
//! flush thread and returns. Writers wait only when the next memtable fills
//! before that flush is done, and get an error (never a hang) when flushing
//! keeps failing or the flush thread is gone.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use common::{Rig, DIR};
use youdaheDB::Engine;

const VALUE: usize = 64 * 1024;
// a 4 MiB memtable fills after about 64 of these
const FILL: usize = 64;

fn value(i: usize) -> String {
    format!("{i:06}{}", "v".repeat(VALUE - 6))
}

fn key(i: usize) -> String {
    format!("k{i:05}")
}

// Puts keys from..to on a thread, counting each one that returns Ok. Stops
// at the first error and returns it.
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

fn within<T: Send + 'static>(secs: u64, what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(f()));
    rx.recv_timeout(Duration::from_secs(secs))
        .unwrap_or_else(|_| panic!("{what} did not finish in {secs}s"))
}

// The point of #16: while a table file is being written (held in its fsync
// here), writes keep landing in a fresh memtable. Only when that one fills
// too do they wait, and they resume once the flush ends.
#[test]
fn writes_continue_while_a_flush_runs_and_wait_only_when_the_next_memtable_fills() {
    let rig = Rig::new(1601);
    let db = rig.open();
    rig.hooks.sst.hold(true);
    let done = Arc::new(AtomicUsize::new(0));
    let total = 4 * FILL;
    let w = writer(&db, 0, total, &done);

    rig.hooks.sst.wait_started(1);
    let stalled = settle(&done, Duration::from_millis(300));
    let tables_while_held = db.sstable_count().unwrap();
    // release before asserting, so a failure fails instead of hanging in drop
    rig.hooks.sst.hold(false);
    assert!(
        stalled >= 2 * FILL - 2,
        "writes stopped at {stalled}: they waited on the first flush"
    );
    assert!(
        stalled < 2 * FILL + 2,
        "{stalled} writes went through with the flush held: memory is unbounded"
    );
    assert_eq!(tables_while_held, 0);
    w.join().unwrap().unwrap();
    db.wait_for_background();
    assert!(db.sstable_count().unwrap() >= 2);
    for i in (0..total).step_by(17) {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
}

// A flush that keeps failing must not leave writers waiting for room that
// never comes: once both memtables are full they get the flush's error.
// An explicit flush() retries, and the engine then takes writes again.
#[test]
fn a_failing_flush_turns_into_write_errors_then_flush_recovers() {
    let rig = Rig::new(1602);
    let db = rig.open();
    rig.hooks.sst.fail.store(true, SeqCst);
    let done = Arc::new(AtomicUsize::new(0));
    let w = writer(&db, 0, 4 * FILL, &done);
    let err = within(30, "writer", move || w.join().unwrap()).unwrap_err();
    let acked = done.load(SeqCst);
    assert!(acked >= FILL, "only {acked} writes before the error {err}");
    assert!(acked <= 2 * FILL + 2, "{acked} writes with flushing broken");

    rig.hooks.sst.fail.store(false, SeqCst);
    db.flush().unwrap();
    db.put("after", "ok").unwrap();
    for i in 0..acked {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
    assert!(db.sstable_count().unwrap() >= 1);
}

// Dropping the engine while flushes fail must return: the thread makes one
// attempt at the frozen memtable and exits. Nothing acknowledged is lost.
#[test]
fn drop_returns_after_failed_flushes_and_reopen_has_every_write() {
    let rig = Rig::new(1603);
    let db = rig.open();
    rig.hooks.sst.fail.store(true, SeqCst);
    let done = Arc::new(AtomicUsize::new(0));
    let w = writer(&db, 0, 4 * FILL, &done);
    let _ = within(30, "writer", move || w.join().unwrap());
    let acked = done.load(SeqCst);
    within(10, "drop", move || drop(db));

    rig.hooks.sst.fail.store(false, SeqCst);
    let db = rig.open();
    for i in 0..acked {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
}

// A panic while writing the table is a failed flush, not a dead engine and
// not a hang.
#[test]
fn a_panic_in_the_flush_thread_is_reported_as_a_failed_flush() {
    let rig = Rig::new(1604);
    let db = rig.open();
    rig.hooks.sst.panic_once.store(true, SeqCst);
    let done = Arc::new(AtomicUsize::new(0));
    let w = writer(&db, 0, 4 * FILL, &done);
    let err = within(30, "writer", move || w.join().unwrap()).unwrap_err();
    assert!(err.contains("panicked"), "{err}");

    db.flush().unwrap();
    db.put("after", "ok").unwrap();
    let acked = done.load(SeqCst);
    for i in 0..acked {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
    within(10, "drop", move || drop(db));
}

// After a simulated crash, a flush thread from the dead "process" must not
// touch the recovered files (MemEnv fences it), and dropping that old engine
// must not break the new one.
#[test]
fn a_flush_thread_that_outlives_a_crash_cannot_touch_the_new_engine() {
    let rig = Rig::new(1605);
    let old = rig.open();
    rig.hooks.sst.hold(true);
    let done = Arc::new(AtomicUsize::new(0));
    let w = writer(&old, 0, FILL + 4, &done);
    rig.hooks.sst.wait_started(1);
    w.join().unwrap().unwrap();

    rig.mem.crash();
    let db = Engine::open_with_env(&rig.env, DIR).unwrap();
    rig.hooks.sst.hold(false);
    within(10, "dropping the pre-crash engine", move || drop(old));

    for i in 0..FILL + 4 {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
    assert_eq!(
        db.sstable_count().unwrap(),
        0,
        "the dead thread installed a table"
    );
    db.put("x", "y").unwrap();
    db.flush().unwrap();
    drop(db);
    let db = rig.open();
    assert_eq!(db.get("x").unwrap().as_deref(), Some("y"));
    assert_eq!(db.get(&key(3)).unwrap(), Some(value(3)));
}

// Many writers through many flushes: nothing acknowledged goes missing, and
// they never all end up waiting at once with nothing running (a lost wakeup
// would hang this test).
#[test]
fn many_writers_through_many_background_flushes_lose_nothing() {
    let rig = Rig::new(1606);
    let db = rig.open();
    let done = Arc::new(AtomicUsize::new(0));
    let per = 2 * FILL;
    let writers: Vec<_> = (0..8)
        .map(|t| writer(&db, t * per, (t + 1) * per, &done))
        .collect();
    within(120, "writers", move || {
        for w in writers {
            w.join().unwrap().unwrap();
        }
    });
    db.wait_for_background();
    assert!(db.sstable_count().unwrap() >= 4);
    drop(db);
    let db = rig.open();
    for i in 0..8 * per {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
}

// Shutdown drains only a frozen memtable. A full active one is left in the
// WAL (replayed on open), so dropping the engine writes no table for it.
#[test]
fn drop_does_not_flush_a_full_active_memtable() {
    let rig = Rig::new(1607);
    let db = rig.open();
    // a memtable just short of full: nothing is frozen, so a table fsync
    // during drop could only be a flush of the active memtable
    for i in 0..FILL - 2 {
        db.put(&key(i), &value(i)).unwrap();
    }
    db.wait_for_background();
    assert_eq!(rig.hooks.sst.started.load(SeqCst), 0);
    within(10, "drop", move || drop(db));
    assert_eq!(
        rig.hooks.sst.started.load(SeqCst),
        0,
        "drop flushed the active memtable"
    );
    let db = rig.open();
    assert_eq!(db.sstable_count().unwrap(), 0);
    for i in 0..FILL - 2 {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "{}", key(i));
    }
}
