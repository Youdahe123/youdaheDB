#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! Batch writes (#70): one log frame and one fsync per batch, applied whole.
//! Per engine a batch is atomic across a crash and to concurrent readers.

mod common;

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::thread;

use common::*;
use youdaheDB::env::EnvRef;
use youdaheDB::{Engine, WriteBatch};

fn wal0() -> PathBuf {
    PathBuf::from(DIR).join("wal-000000.log")
}

// every key of the batch present with its value, or every key absent
fn all_or_none(db: &Engine, keys: &[String], value: &str) -> bool {
    let got: Vec<_> = keys.iter().map(|k| db.get(k).unwrap()).collect();
    got.iter().all(|v| v.as_deref() == Some(value)) || got.iter().all(Option::is_none)
}

#[test]
fn each_batch_costs_one_wal_fsync() {
    let rig = Rig::new(1);
    let db = rig.open();
    for n in [1usize, 10, 1000] {
        let base = rig.syncs();
        let pairs: Vec<(String, String)> = (0..n)
            .map(|i| (format!("b{n}-{i:04}"), format!("v{i}")))
            .collect();
        let refs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        db.put_batch(&refs).unwrap();
        assert_eq!(rig.syncs() - base, 1, "batch of {n}");
        for (k, v) in &pairs {
            assert_eq!(db.get(k).unwrap().as_deref(), Some(v.as_str()));
        }
    }
    let base = rig.syncs();
    db.delete_batch(&["b10-0000", "b10-0001", "never-written"])
        .unwrap();
    assert_eq!(rig.syncs() - base, 1);
    assert_eq!(db.get("b10-0001").unwrap(), None);
}

#[test]
fn entries_apply_in_order_and_the_last_write_to_a_key_wins() {
    let rig = Rig::new(2);
    let db = rig.open();
    db.put("b", "old").unwrap();
    db.flush().unwrap(); // "b" now lives in a table the batch must shadow
    let mut batch = WriteBatch::new();
    batch
        .put("a", "1")
        .delete("a")
        .put("a", "2")
        .delete("b")
        .put("c", "x")
        .put("c", "y");
    assert_eq!(batch.len(), 6);
    db.write(batch).unwrap();
    let check = |db: &Engine| {
        assert_eq!(db.get("a").unwrap().as_deref(), Some("2"));
        assert_eq!(db.get("b").unwrap(), None);
        assert_eq!(db.get("c").unwrap().as_deref(), Some("y"));
    };
    check(&db);
    drop(db);
    rig.mem.crash();
    check(&rig.open());
}

#[test]
fn an_empty_batch_is_a_no_op() {
    let rig = Rig::new(3);
    let db = rig.open();
    let base = rig.syncs();
    db.write(WriteBatch::new()).unwrap();
    db.put_batch(&[]).unwrap();
    db.delete_batch(&[]).unwrap();
    assert_eq!(rig.syncs(), base);
    assert_eq!(db.queued_requests(), 0);
}

#[test]
fn an_invalid_batch_writes_nothing() {
    let rig = Rig::new(4);
    let db = rig.open();
    let base = rig.syncs();

    // one entry over the value limit fails the whole batch, up front
    let mut batch = WriteBatch::new();
    batch
        .put("ok", "v")
        .put("big", &"x".repeat(5 * 1024 * 1024));
    let err = db.write(batch).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // every entry legal, but the frame would pass 16 MiB
    let four_mib = "y".repeat(4 * 1024 * 1024);
    let mut batch = WriteBatch::new();
    for i in 0..5 {
        batch.put(&format!("huge{i}"), &four_mib);
    }
    let err = db.write(batch).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    assert_eq!(rig.syncs(), base, "nothing reached the log");
    assert_eq!(db.get("ok").unwrap(), None);
    assert_eq!(db.get("huge0").unwrap(), None);
    db.put("still", "works").unwrap();
}

// A small put and a batch whose log body is 50 bytes under the 16 MiB frame
// limit, queued together. In one group their frame would pass the limit and
// both would fail; the leader must count the batch's whole body and commit
// them as separate frames, so both succeed.
#[test]
fn a_big_batch_never_makes_its_neighbours_fail() {
    let rig = Rig::new(5);
    let db = rig.open();
    let base = rig.syncs();
    rig.hooks.hold(true);
    let lead = {
        let db = db.clone();
        thread::spawn(move || db.put("lead", "v"))
    };
    rig.hooks.wait_started(base + 1);
    let small = {
        let db = db.clone();
        thread::spawn(move || db.put("small", &"v".repeat(100)))
    };
    wait_queued(&db, 1);
    let big = {
        let db = db.clone();
        thread::spawn(move || {
            // body = per entry 8 + key + value; aim for MAX - 50
            const MAX: usize = 16 * 1024 * 1024;
            let four = 4 * 1024 * 1024;
            let last = MAX - 50 - 3 * (8 + 5 + four) - (8 + 5);
            let mut batch = WriteBatch::new();
            for i in 0..3 {
                batch.put(&format!("big{i:02}"), &"z".repeat(four));
            }
            batch.put("big03", &"z".repeat(last));
            db.write(batch)
        })
    };
    wait_queued(&db, 2);
    rig.hooks.hold(false);
    lead.join().unwrap().unwrap();
    small.join().unwrap().unwrap();
    big.join().unwrap().unwrap();
    assert_eq!(db.get("small").unwrap().map(|v| v.len()), Some(100));
    assert_eq!(
        db.get("big00").unwrap().map(|v| v.len()),
        Some(4 * 1024 * 1024)
    );
    // lead, then the small put, then the batch alone
    assert!(rig.syncs() - base >= 3);
}

// A reader never sees half a batch, including while flushes freeze and swap
// the memtable underneath it.
#[test]
fn readers_see_all_of_a_batch_or_none_of_it() {
    let rig = Rig::new(6);
    let db = rig.open();
    let stop = Arc::new(AtomicBool::new(false));
    let rounds = 1500;
    let writer = {
        let db = db.clone();
        thread::spawn(move || {
            // ~4 KiB values: 1500 rounds cross several memtable flushes
            let pad = "p".repeat(4096);
            for v in 1..=rounds {
                let val = format!("{v:06}{pad}");
                db.put_batch(&[("vis:a", &val), ("vis:b", &val)]).unwrap();
            }
        })
    };
    let flusher = {
        let db = db.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            while !stop.load(SeqCst) {
                db.flush().unwrap();
                thread::yield_now();
            }
        })
    };
    let ver = |v: Option<String>| v.map_or(0, |s| s[..6].parse::<u32>().unwrap());
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let db = db.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                let mut checks = 0u64;
                while !stop.load(SeqCst) {
                    // one guard: both keys from the same moment
                    {
                        let scan = db.scan_prefix("vis:").unwrap();
                        let rows: Vec<_> = scan.iter().unwrap().map(Result::unwrap).collect();
                        if !rows.is_empty() {
                            assert_eq!(rows.len(), 2, "half a batch in one view");
                            assert_eq!(
                                rows[0].1[..6],
                                rows[1].1[..6],
                                "a and b from different batches in one view"
                            );
                        }
                    }
                    // two gets: b first, so a can only be the same or newer
                    let b = ver(db.get("vis:b").unwrap());
                    let a = ver(db.get("vis:a").unwrap());
                    assert!(a >= b, "a={a} older than b={b}: saw b's batch without a's");
                    checks += 1;
                }
                checks
            })
        })
        .collect();
    writer.join().unwrap();
    stop.store(true, SeqCst);
    flusher.join().unwrap();
    for r in readers {
        assert!(r.join().unwrap() > 0);
    }
    db.wait_for_background(); // the flush runs on its own thread (#16)
    assert!(db.sstable_count().unwrap() > 0);
}

// The batch's fsync fails. Before reopen, none of it is visible. After a power
// cut, none of it survives (it was never synced); after a clean reopen the
// written-but-unsynced frame may come back, but only whole.
#[test]
fn a_failed_batch_fsync_leaves_all_or_none() {
    for power_cut in [true, false] {
        let rig = Rig::new(7);
        let db = rig.open();
        db.put("before", "ok").unwrap();
        let keys: Vec<String> = (0..50).map(|i| format!("f{i:02}")).collect();
        let base = rig.syncs();
        rig.hooks.fail_at.store(base + 1, SeqCst);
        let mut batch = WriteBatch::new();
        for k in &keys {
            batch.put(k, "v");
        }
        let err = db.write(batch).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(keys.iter().all(|k| db.get(k).unwrap().is_none()));
        drop(db);
        if power_cut {
            rig.mem.crash();
        }
        let db = rig.open();
        assert_eq!(db.get("before").unwrap().as_deref(), Some("ok"));
        assert!(
            all_or_none(&db, &keys, "v"),
            "power_cut={power_cut}: half a batch"
        );
        if power_cut {
            assert!(
                db.get(&keys[0]).unwrap().is_none(),
                "an unsynced batch survived power loss"
            );
        }
    }
}

// Power loss can leave any prefix of the batch's frame on disk, or its pages
// out of order. Whatever survives, the database opens and has all of the
// batch or none of it.
#[test]
fn every_torn_prefix_of_a_batch_frame_leaves_all_or_none() {
    let rig = Rig::new(8);
    let db = rig.open();
    db.put("acked", "yes").unwrap();
    let start = rig.mem.read_all(&wal0()).unwrap().len();
    let keys: Vec<String> = (0..40).map(|i| format!("t{i:02}")).collect();
    let mut batch = WriteBatch::new();
    for k in &keys {
        batch.put(k, "value-of-some-length");
    }
    db.write(batch).unwrap();
    drop(db);
    let full = rig.mem.read_all(&wal0()).unwrap();
    assert!(full.len() > start + 16);

    let mut cases = 0;
    for cut in start..=full.len() {
        rig.mem.write_all(&wal0(), &full[..cut]).unwrap();
        let db = rig.open();
        assert_eq!(db.get("acked").unwrap().as_deref(), Some("yes"));
        let present = db.get(&keys[0]).unwrap().is_some();
        assert!(
            all_or_none(&db, &keys, "value-of-some-length"),
            "cut at {cut}"
        );
        assert_eq!(present, cut == full.len(), "cut at {cut}");
        cases += 1;
    }
    // pages written out of order: the tail is there, a middle stretch isn't
    let mut holed = full.clone();
    let body = start + 16;
    for b in &mut holed[body + (full.len() - body) / 3..body + (full.len() - body) / 2] {
        *b = 0;
    }
    rig.mem.write_all(&wal0(), &holed).unwrap();
    let db = rig.open();
    assert_eq!(db.get("acked").unwrap().as_deref(), Some("yes"));
    assert!(keys.iter().all(|k| db.get(k).unwrap().is_none()));
    eprintln!("{} torn prefixes checked", cases);
}

#[test]
fn a_batch_bigger_than_the_memtable_commits_and_flushes() {
    let rig = Rig::new(9);
    let db = rig.open();
    let mib = "m".repeat(1024 * 1024);
    let mut batch = WriteBatch::new();
    for i in 0..6 {
        batch.put(&format!("m{i}"), &mib);
    }
    db.write(batch).unwrap();
    db.wait_for_background(); // the flush runs on its own thread (#16)
    assert!(
        db.sstable_count().unwrap() > 0,
        "a 6 MiB batch fills the 4 MiB memtable"
    );
    let check = |db: &Engine| {
        for i in 0..6 {
            assert_eq!(
                db.get(&format!("m{i}")).unwrap().map(|v| v.len()),
                Some(1024 * 1024)
            );
        }
    };
    check(&db);
    drop(db);
    rig.mem.crash();
    check(&rig.open());
}

// Batches and single writes from many threads at once, then a power cut:
// everything acked is there.
#[test]
fn concurrent_batches_and_puts_survive_a_crash() {
    let rig = Rig::new(10);
    let db = rig.open();
    let handles: Vec<_> = (0..16)
        .map(|t| {
            let db = db.clone();
            thread::spawn(move || {
                for round in 0..40 {
                    if t % 2 == 0 {
                        let mut batch = WriteBatch::new();
                        for i in 0..25 {
                            batch.put(&format!("t{t:02}-r{round:02}-{i:02}"), &"b".repeat(500));
                        }
                        db.write(batch).unwrap();
                    } else {
                        db.put(&format!("t{t:02}-r{round:02}"), &"s".repeat(500))
                            .unwrap();
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let check = |db: &Engine| {
        for t in 0..16 {
            for round in 0..40 {
                if t % 2 == 0 {
                    for i in 0..25 {
                        assert!(db
                            .get(&format!("t{t:02}-r{round:02}-{i:02}"))
                            .unwrap()
                            .is_some());
                    }
                } else {
                    assert!(db.get(&format!("t{t:02}-r{round:02}")).unwrap().is_some());
                }
            }
        }
    };
    check(&db);
    drop(db);
    rig.mem.crash();
    check(&rig.open());
}

// ---- measurement ----

// Real disk, real fsync. Run in release:
//   cargo test --release --test batch_write -- --ignored --nocapture
#[test]
#[ignore = "benchmark: run in release with --ignored --nocapture"]
fn batch_write_throughput() {
    let runs: usize = std::env::var("BW_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    println!("batch,run,entries,entries_per_s,fsyncs_per_entry");
    for run in 0..runs {
        for size in [1usize, 10, 100, 1000] {
            let dir = std::env::temp_dir()
                .join(format!("ydb-bw-bench-{}-{size}-{run}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let hooks = Arc::new(Hooks::default());
            let env: EnvRef = Arc::new(HookEnv {
                inner: youdaheDB::env::std_env(),
                hooks: hooks.clone(),
            });
            let db = Engine::open_with_env(&env, dir.to_str().unwrap()).unwrap();
            let value = "x".repeat(1024);
            let total = match size {
                1 => 1000,
                10 => 5000,
                _ => 20000,
            };
            let base = hooks.started.load(SeqCst);
            let start = std::time::Instant::now();
            for b in 0..total / size {
                let mut batch = WriteBatch::new();
                for i in 0..size {
                    batch.put(&format!("k{b:06}-{i:04}"), &value);
                }
                db.write(batch).unwrap();
            }
            let secs = start.elapsed().as_secs_f64();
            let syncs = hooks.started.load(SeqCst) - base;
            println!(
                "{size},{run},{total},{:.0},{:.4}",
                total as f64 / secs,
                syncs as f64 / total as f64
            );
            drop(db);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
