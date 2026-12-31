use super::*;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Barrier};
use std::thread;
use std::time::Duration;

pub(super) struct TestDir(pub(super) PathBuf);

impl TestDir {
    pub(super) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "youdahedb-engine-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create test directory: {e}"),
            }
        }
    }
    fn open(&self) -> Engine {
        Engine::open(self.0.to_str().unwrap()).unwrap()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!(
                "could not clean test directory {}: {error}",
                self.0.display()
            );
        }
    }
}

fn rows(db: &Engine) -> Vec<(String, String)> {
    db.scan()
        .unwrap()
        .iter()
        .unwrap()
        .collect::<io::Result<_>>()
        .unwrap()
}

#[test]
fn engine_is_send_and_sync() {
    fn assert_traits<T: Send + Sync>() {}
    assert_traits::<Engine>();
}

#[test]
fn readers_overlap_and_exclude_a_writer() {
    let dir = TestDir::new();
    let db = dir.open();
    db.put("key", "value").unwrap();
    let held = db.read().unwrap();
    let other = db.clone();
    let (send, recv) = mpsc::channel();
    let worker = thread::spawn(move || {
        send.send(other.get("key")).unwrap();
    });
    let result = recv.recv_timeout(Duration::from_secs(5));
    assert!(matches!(
        db.inner.try_write(),
        Err(std::sync::TryLockError::WouldBlock)
    ));
    drop(held);
    worker.join().unwrap();
    assert_eq!(result.unwrap().unwrap(), Some("value".into()));
    assert!(db.inner.try_write().is_ok());
}

#[test]
fn scan_blocks_writer_and_early_drop_allows_progress() {
    let dir = TestDir::new();
    let db = dir.open();
    db.put("a", "old").unwrap();
    db.put("b", "old").unwrap();
    db.flush().unwrap();
    let scan = db.scan().unwrap();
    let mut entries = scan.iter().unwrap();
    assert_eq!(entries.next().unwrap().unwrap(), ("a".into(), "old".into()));
    let other = db.clone();
    let (attempt_tx, attempt_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let blocked = matches!(
            other.inner.try_write(),
            Err(std::sync::TryLockError::WouldBlock)
        );
        attempt_tx.send(blocked).unwrap();
        done_tx.send(other.put("b", "new")).unwrap();
    });
    assert!(attempt_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    // Re-iterating this guard acquires no recursive lock. The queued writer
    // cannot change the view between its first and last row.
    assert_eq!(
        scan.iter()
            .unwrap()
            .collect::<io::Result<Vec<_>>>()
            .unwrap(),
        vec![("a".into(), "old".into()), ("b".into(), "old".into())]
    );
    drop(entries); // abandon the scan before its last row
    assert!(matches!(
        db.inner.try_write(),
        Err(std::sync::TryLockError::WouldBlock)
    ));
    drop(scan);
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    worker.join().unwrap();
    assert_eq!(db.get("b").unwrap(), Some("new".into()));
}

#[test]
fn scan_streams_rows_before_a_later_disk_error_and_releases_on_drop() {
    let dir = TestDir::new();
    let db = dir.open();
    db.put("a", "first").unwrap();
    db.put("b", "corrupt-me").unwrap();
    db.flush().unwrap();
    let path = dir.0.join("sst-000000.sst");
    let mut bytes = fs::read(&path).unwrap();
    let offset = bytes
        .windows(b"corrupt-me".len())
        .position(|b| b == b"corrupt-me")
        .unwrap();
    bytes[offset] = 0xff; // invalid UTF-8 in the second value, not its index
    fs::write(path, bytes).unwrap();
    {
        let scan = db.scan().unwrap();
        let mut entries = scan.iter().unwrap();
        assert_eq!(
            entries.next().unwrap().unwrap(),
            ("a".into(), "first".into())
        );
        assert_eq!(
            entries.next().unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
    // the background threads may hold the lock for a moment after a flush
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while db.inner.try_write().is_err() {
        assert!(std::time::Instant::now() < deadline, "scan kept the lock");
        thread::sleep(Duration::from_millis(5));
    }
    db.put("new", "value").unwrap();
}

#[test]
fn poisoned_writer_returns_errors_from_every_operation() {
    let dir = TestDir::new();
    let db = dir.open();
    let other = db.clone();
    assert!(thread::spawn(move || {
        let _guard = other.write_lock().unwrap();
        panic!("simulate a panic during mutation");
    })
    .join()
    .is_err());
    let errors = [
        db.get("k").unwrap_err(),
        db.put("k", "v").unwrap_err(),
        db.delete("k").unwrap_err(),
        db.scan().err().unwrap(),
        db.scan_range(None, None).err().unwrap(),
        db.scan_prefix("").err().unwrap(),
        db.flush().unwrap_err(),
        db.sstable_count().unwrap_err(),
    ];
    for error in errors {
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error.to_string().contains("poisoned"));
    }
}

#[test]
fn competing_writes_deletes_scans_and_flushes_survive_reopen() {
    const WRITERS: usize = 4;
    const READERS: usize = 4;
    const ROUNDS: usize = 24;
    let dir = TestDir::new();
    let db = dir.open();
    let phase = Arc::new(Barrier::new(WRITERS + READERS));
    thread::scope(|scope| {
        for writer in 0..WRITERS {
            let db = db.clone();
            let phase = phase.clone();
            scope.spawn(move || {
                for round in 0..ROUNDS {
                    phase.wait();
                    if round % 2 == 0 {
                        db.put("shared", &format!("{round}:{writer}")).unwrap();
                    } else {
                        db.delete("shared").unwrap();
                    }
                    db.put(&format!("writer:{writer}"), &round.to_string())
                        .unwrap();
                    if writer == 0 {
                        db.flush().unwrap();
                    }
                    phase.wait(); // all writes in this round have completed
                    phase.wait(); // every reader verified this round
                }
            });
        }
        for _ in 0..READERS {
            let db = db.clone();
            let phase = phase.clone();
            scope.spawn(move || {
                for round in 0..ROUNDS {
                    phase.wait();
                    for _ in 0..4 {
                        if let Some(value) = db.get("shared").unwrap() {
                            let visible_round: usize =
                                value.split(':').next().unwrap().parse().unwrap();
                            assert_eq!(
                                visible_round,
                                if round % 2 == 0 { round } else { round - 1 }
                            );
                        }
                        let view = rows(&db);
                        assert!(view.windows(2).all(|w| w[0].0 < w[1].0));
                    }
                    phase.wait();
                    let value = db.get("shared").unwrap();
                    if round % 2 == 0 {
                        assert!(value.unwrap().starts_with(&format!("{round}:")));
                    } else {
                        assert_eq!(value, None);
                        assert!(!rows(&db).iter().any(|(k, _)| k == "shared"));
                    }
                    phase.wait();
                }
            });
        }
    });
    db.put("unflushed", "survives").unwrap();
    let expected = rows(&db);
    for writer in 0..WRITERS {
        assert_eq!(
            db.get(&format!("writer:{writer}")).unwrap(),
            Some((ROUNDS - 1).to_string())
        );
    }
    drop(db);
    let reopened = dir.open();
    assert_eq!(rows(&reopened), expected);
    assert_eq!(reopened.get("shared").unwrap(), None);
    assert_eq!(reopened.get("unflushed").unwrap(), Some("survives".into()));
}

#[test]
fn directory_ownership_lasts_until_the_last_clone_is_dropped() {
    let dir = TestDir::new();
    let db = dir.open();
    let clone = db.clone();
    drop(db);
    let error = Engine::open(dir.0.join(".").to_str().unwrap())
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    clone.put("k", "v").unwrap();
    drop(clone);
    assert!(dir.0.join("LOCK").exists());
    assert_eq!(dir.open().get("k").unwrap(), Some("v".into()));
}

#[test]
fn failed_open_releases_directory_ownership() {
    let dir = TestDir::new();
    let corrupt_table = dir.0.join("sst-000000.sst");
    fs::write(&corrupt_table, b"bad").unwrap();
    assert_eq!(
        Engine::open(dir.0.to_str().unwrap()).err().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
    fs::remove_file(corrupt_table).unwrap();
    let db = dir.open();
    db.put("k", "v").unwrap();
}

#[cfg(unix)]
#[test]
fn a_symlink_does_not_bypass_directory_ownership() {
    let dir = TestDir::new();
    let aliases = TestDir::new();
    let db = dir.open();
    let alias = aliases.0.join("alias");
    std::os::unix::fs::symlink(&dir.0, &alias).unwrap();
    let error = Engine::open(alias.to_str().unwrap()).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    db.put("k", "v").unwrap();
}

#[test]
fn bounded_scan_guards_exclude_writers_until_dropped() {
    let dir = TestDir::new();
    let db = dir.open();
    db.put("a", "old").unwrap();
    db.put("b", "old").unwrap();
    for prefix in [false, true] {
        for mode in 0..3 {
            let scan = if prefix {
                db.scan_prefix(if mode == 2 { "missing" } else { "" })
                    .unwrap()
            } else {
                db.scan_range(Some(if mode == 2 { "z" } else { "a" }), Some("c"))
                    .unwrap()
            };
            let mut iter = scan.iter().unwrap();
            if mode == 0 {
                assert!(iter.next().unwrap().is_ok());
            } else {
                for row in iter.by_ref() {
                    row.unwrap();
                }
            }
            drop(iter);
            let other = db.clone();
            let (attempt_tx, attempt_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let worker = thread::spawn(move || {
                attempt_tx
                    .send(matches!(
                        other.inner.try_write(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ))
                    .unwrap();
                done_tx.send(other.put("b", "new")).unwrap();
            });
            assert!(attempt_rx.recv_timeout(Duration::from_secs(5)).unwrap());
            assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
            drop(scan);
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            worker.join().unwrap();
        }
    }
}

#[test]
fn bounded_scans_surface_open_and_iteration_errors_and_release_lock() {
    for prefix in [false, true] {
        for missing in [false, true] {
            let dir = TestDir::new();
            let db = dir.open();
            db.put("a", "first").unwrap();
            db.put("b", "second").unwrap();
            db.flush().unwrap();
            let path = dir.0.join("sst-000000.sst");
            if missing {
                fs::remove_file(&path).unwrap();
            } else {
                // 16 byte header, one intact 22 byte record, then 1 byte of the next.
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(16 + 22 + 1)
                    .unwrap();
            }
            let scan = if prefix {
                db.scan_prefix("").unwrap()
            } else {
                db.scan_range(Some("a"), Some("c")).unwrap()
            };
            if missing {
                assert_eq!(scan.iter().err().unwrap().kind(), io::ErrorKind::NotFound);
            } else {
                let mut iter = scan.iter().unwrap();
                assert_eq!(iter.next().unwrap().unwrap(), ("a".into(), "first".into()));
                assert_eq!(
                    iter.next().unwrap().unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof
                );
            }
            assert!(matches!(
                db.inner.try_write(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            drop(scan);
            // a background flush or compaction may hold the lock for a moment
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while db.inner.try_write().is_err() {
                assert!(std::time::Instant::now() < deadline, "scan kept the lock");
                thread::sleep(Duration::from_millis(5));
            }
            db.put("new", "v").unwrap();
        }
    }
}

// ---- QA adversarial tests (issue #7) ----

fn qa_snapshot(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read(&p).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

// A damaged record in the middle of the WAL with acked records after it:
// Engine::open must fail with a Corruption and leave every file untouched,
// and keep refusing on a second attempt.
#[test]
fn qa_engine_open_refuses_mid_wal_corruption_and_leaves_dir_untouched() {
    let dir = TestDir::new();
    {
        let db = dir.open();
        db.put("a", "1").unwrap();
        db.flush().unwrap(); // also put an sstable in the dir
        db.put("b", "2").unwrap();
        db.put("c", "3").unwrap();
        db.put("d", "4").unwrap();
    }
    let wal = newest_wal(&dir.0);
    let mut bytes = fs::read(&wal).unwrap();
    // header(16) + frame "b"/"2" is 26 bytes (16 head, 8 lengths, 2 body);
    // flip a byte inside "c"'s frame head
    bytes[16 + 26 + 5] ^= 0x01;
    fs::write(&wal, &bytes).unwrap();
    let before = qa_snapshot(&dir.0);

    for _ in 0..2 {
        let err = Engine::open(dir.0.to_str().unwrap())
            .err()
            .expect("open must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let c = crate::Corruption::of(&err).expect("Corruption payload");
        assert_eq!(c.offset, 16 + 26);
        assert_eq!(
            qa_snapshot(&dir.0),
            before,
            "data dir modified by failed open"
        );
    }
}

// Torn tail at engine level: everything acked before the tear survives, and
// new writes after reopen survive another reopen.
#[test]
fn qa_engine_torn_tail_recovers_and_keeps_new_writes() {
    let dir = TestDir::new();
    {
        let db = dir.open();
        for i in 0..10 {
            db.put(&format!("k{i}"), &format!("v{i}")).unwrap();
        }
    }
    let wal = newest_wal(&dir.0);
    let len = fs::metadata(&wal).unwrap().len();
    fs::OpenOptions::new()
        .write(true)
        .open(&wal)
        .unwrap()
        .set_len(len - 2)
        .unwrap();
    {
        let db = dir.open();
        for i in 0..9 {
            assert_eq!(db.get(&format!("k{i}")).unwrap(), Some(format!("v{i}")));
        }
        assert_eq!(db.get("k9").unwrap(), None);
        db.put("new", "x").unwrap();
    }
    let db = dir.open();
    assert_eq!(db.get("new").unwrap(), Some("x".into()));
    assert_eq!(db.get("k8").unwrap(), Some("v8".into()));
}

// QA (b): an oversized key is refused with InvalidInput, the engine keeps
// working, and a reopen still has the data written before and after
#[test]
fn qa_engine_oversized_key_refused_and_engine_survives() {
    let dir = TestDir::new();
    {
        let db = dir.open();
        db.put("before", "1").unwrap();
        let big = "k".repeat(crate::record::MAX_KEY_LEN + 1);
        assert_eq!(
            db.put(&big, "v").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let max = "m".repeat(crate::record::MAX_KEY_LEN);
        db.put(&max, "edge").unwrap();
        db.put("after", "2").unwrap();
        assert_eq!(db.get("before").unwrap(), Some("1".into()));
    }
    let db = dir.open();
    assert_eq!(db.get("before").unwrap(), Some("1".into()));
    assert_eq!(db.get("after").unwrap(), Some("2".into()));
    let max = "m".repeat(crate::record::MAX_KEY_LEN);
    assert_eq!(db.get(&max).unwrap(), Some("edge".into()));
}

// ---- QA adversarial tests (issue #8) ----

// (e) a WAL corrupt mid-log makes Engine::open fail, and the failed open must
// not touch anything: not the multi-edit MANIFEST, not live or orphan ssts,
// not a leftover MANIFEST.tmp. Second scenario adds a torn manifest tail
// (an uncommitted last edit), which open must also leave alone when it fails.
#[test]
fn qa_failed_open_on_corrupt_wal_leaves_manifest_and_tables_untouched() {
    for torn_manifest in [false, true] {
        let dir = TestDir::new();
        {
            let db = dir.open();
            db.put("a", "1").unwrap();
            db.flush().unwrap();
            db.put("z", "0").unwrap();
            db.flush().unwrap();
            db.compact().unwrap();
            db.put("q", "9").unwrap();
            db.flush().unwrap(); // manifest now holds several unsnapshotted edits
            db.put("b", "2").unwrap();
            db.put("c", "3").unwrap();
            db.put("d", "4").unwrap();
        }
        let wal = newest_wal(&dir.0);
        let mut bytes = fs::read(&wal).unwrap();
        bytes[16 + 18 + 5] ^= 0x01; // inside "c", with "d" intact after it
        fs::write(&wal, &bytes).unwrap();
        fs::write(dir.0.join("sst-000077.sst"), b"orphan").unwrap();
        fs::write(dir.0.join("MANIFEST.tmp"), b"half a rewrite").unwrap();
        if torn_manifest {
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(dir.0.join("MANIFEST"))
                .unwrap();
            std::io::Write::write_all(&mut f, &[0x07, 0, 0]).unwrap();
        }
        let before = qa_snapshot(&dir.0);
        for attempt in 0..2 {
            let err = Engine::open(dir.0.to_str().unwrap())
                .err()
                .expect("open must fail on mid-log wal corruption");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
            let after = qa_snapshot(&dir.0);
            let changed: Vec<_> = before
                .iter()
                .filter(|f| !after.contains(f))
                .map(|f| f.0.clone())
                .collect();
            assert_eq!(
                after.len(),
                before.len(),
                "torn_manifest={torn_manifest} attempt {attempt}: files added/removed"
            );
            assert!(
                changed.is_empty(),
                "torn_manifest={torn_manifest} attempt {attempt}: failed open modified {changed:?}"
            );
        }
    }
}

// the WAL segment the last open was writing to
fn newest_wal(dir: &std::path::Path) -> std::path::PathBuf {
    let mut segments: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect();
    segments.sort();
    segments.pop().expect("no wal segment")
}

// QA #9 (d): 4 concurrent writers cross many 4 KiB segment boundaries (one
// also flushing now and then); after reopen every acked write is present.
#[test]
fn qa_concurrent_writers_across_segments_survive_reopen() {
    let dir = TestDir::new();
    let per = 500;
    {
        let db = std::sync::Arc::new(dir.open());
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let db = db.clone();
                thread::spawn(move || {
                    for i in 0..per {
                        db.put(
                            &format!("t{t}-{i:04}"),
                            &format!("val-{t}-{i}-{}", "x".repeat(64)),
                        )
                        .unwrap();
                        if t == 0 && i % 150 == 149 {
                            db.flush().unwrap();
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }
    let db = dir.open();
    for t in 0..4 {
        for i in 0..per {
            assert_eq!(
                db.get(&format!("t{t}-{i:04}")).unwrap(),
                Some(format!("val-{t}-{i}-{}", "x".repeat(64))),
                "t{t} i{i} lost"
            );
        }
    }
    let segs = fs::read_dir(&dir.0)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "log")
        })
        .count();
    eprintln!("qa concurrent: {segs} segments on disk after reopen");
}

// QA #10: a plain put loop through Engine crosses memtable-full several times,
// so leveled compaction runs on its own; newest values win and deleted keys
// stay deleted through scan_prefix, scan_range, get and a reopen
#[test]
fn qa_lvl_engine_put_loop_triggers_auto_compaction() {
    let dir = TestDir::new();
    let db = dir.open();
    let mut model = std::collections::BTreeMap::new();
    let big = "x".repeat(200 * 1024);
    for round in 0..6 {
        for i in 0..60 {
            let key = format!("{}:{i:02}", ["p", "q"][i % 2]);
            if (i + round) % 7 == 0 {
                db.delete(&key).unwrap();
                model.remove(&key);
            } else {
                let v = format!("{round}-{big}");
                db.put(&key, &v).unwrap();
                model.insert(key, v);
            }
        }
    }
    db.wait_for_background(); // the flush runs on its own thread (#16)
    let stats = db.stats().unwrap();
    assert!(stats.flushes >= 5, "flushes {}", stats.flushes);
    assert!(stats.compactions >= 1, "no auto compaction ran: {stats:?}");
    assert!(db.sstable_count().unwrap() < stats.flushes as usize);
    let check = |db: &Engine| {
        for (k, v) in &model {
            assert_eq!(db.get(k).unwrap().as_deref(), Some(v.as_str()), "get {k}");
        }
        let p: Vec<_> = db
            .scan_prefix("q:")
            .unwrap()
            .iter()
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        let want: Vec<_> = model
            .iter()
            .filter(|(k, _)| k.starts_with("q:"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(p.len(), want.len());
        assert!(p == want, "scan_prefix differs from model");
        let r: Vec<_> = db
            .scan_range(Some("p:15"), Some("q:"))
            .unwrap()
            .iter()
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        let want: Vec<_> = model
            .range("p:15".to_string().."q:".to_string())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert!(r == want, "scan_range differs from model");
        assert!(rows(db) == model.clone().into_iter().collect::<Vec<_>>());
    };
    check(&db);
    drop(db);
    let db = dir.open();
    check(&db);
}

// #12: one memtable fill flushes once, however many writers pile up behind it,
// and every acknowledged write is readable while flushes run
#[test]
fn concurrent_writers_flush_full_tables_and_readers_never_miss_an_acked_write() {
    let dir = TestDir::new();
    let db = dir.open();
    let capacity = 16 * 1024;
    db.write_lock().unwrap().set_memtable_capacity(capacity);
    let threads = 8;
    let per_thread = 300;
    let acked: Arc<Vec<AtomicU64>> = Arc::new((0..threads).map(|_| AtomicU64::new(0)).collect());
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let reader = {
        let (db, acked, done) = (db.clone(), Arc::clone(&acked), Arc::clone(&done));
        thread::spawn(move || {
            let mut checks = 0u64;
            while !done.load(Ordering::Acquire) {
                for t in 0..threads {
                    let n = acked[t].load(Ordering::Acquire);
                    if n > 0 {
                        let k = format!("t{t}:{:05}", n - 1);
                        assert!(db.get(&k).unwrap().is_some(), "acked {k} not readable");
                        checks += 1;
                    }
                }
            }
            checks
        })
    };
    let writers: Vec<_> = (0..threads)
        .map(|t| {
            let (db, acked) = (db.clone(), Arc::clone(&acked));
            thread::spawn(move || {
                for i in 0..per_thread {
                    db.put(&format!("t{t}:{i:05}"), &"v".repeat(40)).unwrap();
                    acked[t].store(i as u64 + 1, Ordering::Release);
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    done.store(true, Ordering::Release);
    assert!(reader.join().unwrap() > 0);

    db.wait_for_background(); // the flush runs on its own thread (#16)
    let s = db.stats().unwrap();
    assert!(
        s.flushes >= 3,
        "expected several flushes, got {}",
        s.flushes
    );
    // no tiny tables from writers queued behind a flush: each holds at least
    // most of a full memtable
    let avg = s.flush_bytes / s.flushes;
    assert!(
        avg as usize >= capacity / 2,
        "average flushed table {avg} bytes"
    );
    let check = |db: &Engine| {
        for t in 0..threads {
            for i in 0..per_thread {
                assert!(db.get(&format!("t{t}:{i:05}")).unwrap().is_some());
            }
        }
    };
    check(&db);
    drop(db);
    check(&dir.open());
}

#[test]
fn a_panic_while_flushing_does_not_wedge_the_engine() {
    let dir = TestDir::new();
    let db = dir.open();
    let poisoner = db.clone();
    let _ = thread::spawn(move || {
        let _g = poisoner.flush_guard();
        panic!("simulated panic mid-flush");
    })
    .join();
    assert!(db.flush_lock.is_poisoned());
    db.put("k", "v").unwrap();
    db.flush().unwrap();
    db.compact().unwrap();
    assert_eq!(db.get("k").unwrap(), Some("v".into()));
}

// ---- QA #12 (frozen memtable): adversarial tests ----

fn qa12_rng(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

// runs `f` on a thread and panics if it doesn't finish in time (deadlock hunt)
fn qa12_within<T: Send + 'static>(
    secs: u64,
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs))
        .unwrap_or_else(|_| panic!("{what}: did not finish in {secs}s (deadlock?)"))
}

// writers own disjoint key spaces and check read-your-writes on every op;
// scanners, a flusher and a compactor run alongside with a tiny memtable.
// Final state must equal the per-writer models, before and after reopen.
#[test]
fn qa12_mixed_ops_with_flush_and_compact_match_a_model_and_survive_reopen() {
    use std::collections::BTreeMap;
    let dir = TestDir::new();
    let db = dir.open();
    db.write_lock().unwrap().set_memtable_capacity(2048);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers = 6;
    let ops = 600;

    let side: Vec<_> = (0..4)
        .map(|role| {
            let (db, stop) = (db.clone(), Arc::clone(&stop));
            thread::spawn(move || {
                let mut n = 0u64;
                while !stop.load(Ordering::Acquire) {
                    match role {
                        0 => db.flush().unwrap(),
                        1 => {
                            db.compact().unwrap();
                            thread::sleep(Duration::from_millis(5));
                        }
                        _ => {
                            let w = n % writers as u64;
                            let rows: Vec<(String, String)> = db
                                .scan_prefix(&format!("w{w}:"))
                                .unwrap()
                                .iter()
                                .unwrap()
                                .collect::<io::Result<_>>()
                                .unwrap();
                            for pair in rows.windows(2) {
                                assert!(pair[0].0 < pair[1].0, "scan unsorted/dup: {pair:?}");
                            }
                            for (k, v) in &rows {
                                assert!(k.starts_with(&format!("w{w}:")), "prefix leak {k}");
                                assert!(v.starts_with(k.as_str()), "value {v} not for {k}");
                            }
                        }
                    }
                    n += 1;
                }
                n
            })
        })
        .collect();

    let handles: Vec<_> = (0..writers)
        .map(|w| {
            let db = db.clone();
            thread::spawn(move || {
                let mut model: BTreeMap<String, Option<String>> = BTreeMap::new();
                let mut seed = 0x9E37_79B9_7F4A_7C15u64 ^ (w as u64 + 1);
                for i in 0..ops {
                    let k = format!("w{w}:{:03}", qa12_rng(&mut seed) % 120);
                    if qa12_rng(&mut seed).is_multiple_of(4) {
                        db.delete(&k).unwrap();
                        model.insert(k.clone(), None);
                    } else {
                        let v = format!("{k}#{i}#{}", "x".repeat((i % 50) as usize));
                        db.put(&k, &v).unwrap();
                        model.insert(k.clone(), Some(v));
                    }
                    assert_eq!(db.get(&k).unwrap(), model[&k], "read-your-write {k} op {i}");
                }
                model
            })
        })
        .collect();
    let models: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    stop.store(true, Ordering::Release);
    for h in side {
        h.join().unwrap();
    }
    let expected: Vec<(String, String)> = models
        .iter()
        .flat_map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.clone().map(|v| (k.clone(), v)))
        })
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .collect();
    db.wait_for_background(); // the flush runs on its own thread (#16)
    assert!(db.stats().unwrap().flushes > 5);
    assert_eq!(rows(&db), expected, "live state != model");
    drop(db);
    let db = dir.open();
    assert_eq!(rows(&db), expected, "state after reopen != model");
    for m in &models {
        for (k, v) in m {
            assert_eq!(&db.get(k).unwrap(), v, "{k} after reopen");
        }
    }
}

// a Scan held while another thread's puts fill the memtable: the writer
// blocks, then finishes once the scan drops
#[test]
fn qa12_scan_held_while_puts_fill_the_memtable_blocks_then_proceeds() {
    let dir = TestDir::new();
    let db = dir.open();
    db.write_lock().unwrap().set_memtable_capacity(1024);
    for i in 0..30 {
        db.put(&format!("pre{i:02}"), &"p".repeat(30)).unwrap();
    }
    let progress = Arc::new(AtomicU64::new(0));
    let scan = db.scan().unwrap();
    let mut it = scan.iter().unwrap();
    assert!(it.next().is_some());
    let writer = {
        let (db, progress) = (db.clone(), Arc::clone(&progress));
        thread::spawn(move || {
            for i in 0..400 {
                db.put(&format!("k{i:04}"), &"v".repeat(40)).unwrap();
                progress.fetch_add(1, Ordering::Release);
            }
        })
    };
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        progress.load(Ordering::Acquire),
        0,
        "writer ran past a held scan"
    );
    drop(it);
    drop(scan);
    qa12_within(60, "writer after scan dropped", move || {
        writer.join().unwrap()
    });
    db.wait_for_background(); // the flush runs on its own thread (#16)
    assert!(db.stats().unwrap().flushes >= 3);
    assert_eq!(rows(&db).len(), 430);
}

// Engine::flush, Engine::compact, puts, deletes and gets all at once, under a
// watchdog
#[test]
fn qa12_flush_compact_and_writes_concurrently_do_not_deadlock() {
    let dir = TestDir::new();
    let db = dir.open();
    db.write_lock().unwrap().set_memtable_capacity(1024);
    let db2 = db.clone();
    qa12_within(120, "flush/compact/write storm", move || {
        let db = db2;
        let mut hs = Vec::new();
        for t in 0..4u64 {
            let db = db.clone();
            hs.push(thread::spawn(move || {
                for i in 0..400u64 {
                    let k = format!("t{t}:{:03}", i % 97);
                    if i % 5 == 0 {
                        db.delete(&k).unwrap();
                    } else {
                        db.put(&k, &format!("{i}")).unwrap();
                    }
                    let _ = db.get(&k).unwrap();
                }
            }));
        }
        for t in 0..2 {
            let db = db.clone();
            hs.push(thread::spawn(move || {
                for _ in 0..60 {
                    if t == 0 {
                        db.flush().unwrap();
                    } else {
                        db.compact().unwrap();
                    }
                }
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
    });
    db.flush().unwrap();
    let before = rows(&db);
    drop(db);
    assert_eq!(rows(&dir.open()), before);
}

// tombstones alone fill the memtable and flush; deletes of keys in older
// tables stay hidden through flush, compaction and reopen
#[test]
fn qa12_delete_only_workload_fills_flushes_and_stays_hidden() {
    let dir = TestDir::new();
    let db = dir.open();
    for i in 0..200 {
        db.put(&format!("k{i:04}"), "old").unwrap();
    }
    db.flush().unwrap();
    db.write_lock().unwrap().set_memtable_capacity(512);
    let flushes = db.stats().unwrap().flushes;
    let hs: Vec<_> = (0..4)
        .map(|t| {
            let db = db.clone();
            thread::spawn(move || {
                for i in (t..2000).step_by(4) {
                    db.delete(&format!("k{i:04}")).unwrap();
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    db.wait_for_background(); // the flush runs on its own thread (#16)
    assert!(
        db.stats().unwrap().flushes > flushes + 10,
        "delete-only workload never flushed"
    );
    let check = |db: &Engine, ctx: &str| {
        assert_eq!(rows(db), vec![], "{ctx}");
        for i in (0..2000).step_by(37) {
            assert_eq!(db.get(&format!("k{i:04}")).unwrap(), None, "{ctx} k{i}");
        }
    };
    check(&db, "live");
    db.compact().unwrap();
    check(&db, "after compact");
    drop(db);
    check(&dir.open(), "after reopen");
}

// a forced flush returns even while other threads keep filling the memtable
#[test]
fn flush_returns_under_steady_writes() {
    let dir = TestDir::new();
    let db = dir.open();
    db.write_lock().unwrap().set_memtable_capacity(1 << 30);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|t| {
            let (db, stop) = (db.clone(), Arc::clone(&stop));
            thread::spawn(move || {
                let mut i = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    db.put(&format!("w{t}:{i}"), "v").unwrap();
                    i += 1;
                }
            })
        })
        .collect();
    thread::sleep(Duration::from_millis(50));
    let before = db.stats().unwrap().flushes;
    let (tx, rx) = mpsc::channel();
    let flusher = db.clone();
    thread::spawn(move || tx.send(flusher.flush()).unwrap());
    let result = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("flush() did not return");
    stop.store(true, Ordering::Relaxed);
    for w in writers {
        w.join().unwrap();
    }
    result.unwrap();
    let flushes = db.stats().unwrap().flushes - before;
    assert!((1..=2).contains(&flushes), "{flushes} flushes");
}
