use super::*;
use crate::env::dying::{Dying, DyingEnv};
use crate::env::mem::{FailedSync, MemEnv};
use crate::lsm::Options;
use crate::{Engine, WriteBatch};
use std::sync::atomic::{AtomicBool, Ordering};

type Model = BTreeMap<String, String>;

fn mem() -> (Arc<MemEnv>, EnvRef) {
    let m = Arc::new(MemEnv::new(7));
    let env: EnvRef = m.clone();
    env.create_dir_all(Path::new("root")).unwrap();
    env.sync_dir(Path::new("root/x")).unwrap();
    (m, env)
}

fn open(env: &EnvRef, dir: &str) -> io::Result<Engine> {
    let opts = Options {
        l0_trigger: 2,
        memtable_size: 2048,
        table_target: 1024,
        ..Options::default()
    };
    Engine::open_with_options(env, dir, opts)
}

fn rows(db: &Engine) -> Model {
    let scan = db.scan().unwrap();
    let rows = scan.iter().unwrap().map(|r| r.unwrap()).collect();
    rows
}

// overwrites and deletes, so the tables hold old versions and tombstones too
fn fill(db: &Engine, n: usize) -> Model {
    for i in 0..n {
        db.put(
            &format!("k{:03}", i % 40),
            &format!("{i}-{}", "v".repeat(60)),
        )
        .unwrap();
        if i % 7 == 0 {
            db.delete(&format!("k{:03}", (i + 3) % 40)).unwrap();
        }
    }
    rows(db)
}

fn restored(env: &EnvRef, backup: &str, to: &str) -> Model {
    restore(env, backup, to).unwrap();
    rows(&open(env, to).unwrap())
}

#[test]
fn a_backup_restores_to_the_same_data() {
    let (_, env) = mem();
    let db = open(&env, "root/db").unwrap();
    let before = fill(&db, 200);
    let info = db.backup("root/new/backup").unwrap();
    assert!(info.tables > 0 && info.bytes > 0);
    assert_eq!(verify(&env, "root/new/backup").unwrap(), info);
    // the backup is of that moment
    db.put("later", "x").unwrap();
    assert_eq!(restored(&env, "root/new/backup", "root/a"), before);
    // and what was restored is an ordinary database
    let a = open(&env, "root/a").unwrap();
    let mut want = before;
    want.extend(fill(&a, 90));
    a.put("more", "y").unwrap();
    a.compact().unwrap();
    want = rows(&a);
    drop(a);
    assert_eq!(rows(&open(&env, "root/a").unwrap()), want);
}

#[test]
fn an_empty_database_can_be_backed_up() {
    let (_, env) = mem();
    let db = open(&env, "root/db").unwrap();
    assert_eq!(
        db.backup("root/b").unwrap(),
        BackupInfo {
            tables: 0,
            bytes: 0
        }
    );
    assert!(restored(&env, "root/b", "root/a").is_empty());
}

#[test]
fn both_ends_must_be_missing_or_empty() {
    let (m, env) = mem();
    let db = open(&env, "root/db").unwrap();
    fill(&db, 60);
    db.backup("root/b").unwrap();
    let image = m.image();
    for dest in ["root/b", "root/db"] {
        assert!(db.backup(dest).is_err(), "backup into {dest}");
    }
    let e = restore(&env, "root/b", "root/db").unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{e}");
    drop(db);
    let e = restore(&env, "root/b", "root/db").unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{e}");
    // two at once: the second one waits for nobody
    env.create_dir_all(Path::new("root/busy")).unwrap();
    let held = env.lock_file(Path::new("root/busy/LOCK")).unwrap();
    let e = restore(&env, "root/b", "root/busy").unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::WouldBlock, "{e}");
    drop(held);
    assert!(restore(&env, "root/b", "root/b").is_err());
    assert!(restore(&env, "root/db", "root/c").is_err());
    assert!(
        !env.exists(Path::new("root/c")),
        "checked before it is made"
    );
    let tables = |image: &BTreeMap<PathBuf, Vec<u8>>| {
        let of = |(p, _): &(&PathBuf, &Vec<u8>)| p.starts_with("root/b");
        image
            .iter()
            .filter(of)
            .map(|(p, b)| (p.clone(), b.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        tables(&image),
        tables(&m.image()),
        "the backup is untouched"
    );
}

#[test]
fn a_replaced_table_stays_until_the_last_snapshot_goes() {
    let (_, env) = mem();
    let db = open(&env, "root/db").unwrap();
    let want = fill(&db, 200);
    db.flush().unwrap();
    db.wait_for_background();
    let one = db.snapshot_for_test();
    let two = db.snapshot_for_test();
    let paths: Vec<PathBuf> = one.tables.iter().map(|t| t.path.clone()).collect();
    assert!(!paths.is_empty());
    db.put("k001", "new").unwrap();
    db.flush().unwrap();
    db.compact().unwrap();
    db.wait_for_background();
    let there = |p: &&PathBuf| env.exists(p);
    assert_eq!(paths.iter().filter(there).count(), paths.len());
    drop(one);
    assert_eq!(paths.iter().filter(there).count(), paths.len());
    let info = write(&env, &two, Path::new("root/b")).unwrap();
    assert_eq!(info.tables, paths.len());
    drop(two);
    assert_eq!(paths.iter().filter(there).count(), 0, "nothing leaks");
    assert_eq!(restored(&env, "root/b", "root/a"), want);
    // the pins themselves are gone too: the next compaction deletes as usual
    db.put("k002", "new").unwrap();
    db.flush().unwrap();
    db.compact().unwrap();
    db.wait_for_background();
    let ssts = env.read_dir(Path::new("root/db")).unwrap();
    let ssts = ssts
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "sst"));
    assert_eq!(ssts.count(), db.sstable_count().unwrap());
}

#[test]
fn a_kept_table_is_swept_by_the_next_open_after_a_crash() {
    let (m, env) = mem();
    let db = open(&env, "root/db").unwrap();
    fill(&db, 200);
    db.flush().unwrap();
    let snapshot = db.snapshot_for_test();
    db.compact().unwrap();
    let want = rows(&db);
    m.crash();
    drop(snapshot);
    drop(db);
    let db = open(&env, "root/db").unwrap();
    assert_eq!(rows(&db), want);
    db.wait_for_background();
    let files = env.read_dir(Path::new("root/db")).unwrap();
    let ssts = files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "sst"));
    assert_eq!(ssts.count(), db.sstable_count().unwrap());
}

// Batches write the same number to two keys, so a backup that split one, or
// mixed tables from two moments, would restore to a pair that disagrees.
#[test]
fn backups_during_writes_and_compactions_are_consistent() {
    let (_, env) = mem();
    let db = open(&env, "root/db").unwrap();
    // stops the writers when a check fails too, or the test would hang
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let stop = AtomicBool::new(false);
    let acked = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|s| {
        s.spawn(|| {
            for i in 1.. {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let mut batch = WriteBatch::new();
                batch.put("a", &i.to_string());
                batch.put(&format!("fill{:03}", i % 200), &"x".repeat(100));
                batch.put("z", &i.to_string());
                db.write(batch).unwrap();
                acked.store(i, Ordering::SeqCst);
            }
        });
        s.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                db.compact().unwrap();
            }
        });
        let _stop = Stop(&stop);
        for n in 0..25 {
            let before = acked.load(Ordering::SeqCst);
            db.backup(&format!("root/b{n}")).unwrap();
            let got = restored(&env, &format!("root/b{n}"), &format!("root/r{n}"));
            let num = |k: &str| got.get(k).map_or(0, |v| v.parse::<u64>().unwrap());
            assert_eq!(num("a"), num("z"), "backup {n}");
            assert!(num("a") >= before, "backup {n} lost an acknowledged write");
        }
    });
}

/// What ends the process: the power (what wasn't synced is gone), or a kill
/// (everything written so far is still there).
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    PowerLoss,
    Killed,
}

// more steps than any of these take, so a sweep that can't finish fails
const MOST_STEPS: u64 = 5000;

fn dying(m: &Arc<MemEnv>, budget: u64, end: End) -> EnvRef {
    let d = Dying::new(m, budget);
    d.kill_only.store(end == End::Killed, Ordering::SeqCst);
    Arc::new(DyingEnv(d))
}

#[test]
fn a_backup_cut_short_at_any_step_is_whole_or_refused() {
    cut_backup(End::PowerLoss);
    cut_backup(End::Killed);
}

fn cut_backup(end: End) {
    for budget in 0..MOST_STEPS {
        let (m, env) = mem();
        let want = fill(&open(&env, "root/db").unwrap(), 60);
        let mortal = dying(&m, budget, end);
        let done = open(&mortal, "root/db").and_then(|db| db.backup("root/b"));
        if end == End::PowerLoss {
            m.crash();
        }
        match verify(&env, "root/b") {
            Ok(_) => assert_eq!(restored(&env, "root/b", "root/a"), want, "step {budget}"),
            Err(e) => assert!(done.is_err(), "step {budget}: finished, then lost: {e}"),
        }
        assert_eq!(rows(&open(&env, "root/db").unwrap()), want, "step {budget}");
        if done.is_ok() {
            assert!(budget > 5);
            return;
        }
    }
    panic!("the backup never finished");
}

#[test]
fn a_restore_cut_short_at_any_step_never_opens_as_part_of_the_data() {
    cut_restore(End::PowerLoss);
    cut_restore(End::Killed);
}

fn cut_restore(end: End) {
    let (m, env) = mem();
    let db = open(&env, "root/db").unwrap();
    let want = fill(&db, 120);
    db.backup("root/b").unwrap();
    drop(db);
    for budget in 0..MOST_STEPS {
        let dest = format!("root/r{budget}");
        let mortal = dying(&m, budget, end);
        let done = restore(&mortal, "root/b", &dest);
        if end == End::PowerLoss {
            m.crash();
        }
        let has_tables = env.read_dir(Path::new(&dest)).is_ok_and(|files| {
            files
                .iter()
                .any(|p| p.extension().is_some_and(|e| e == "sst"))
        });
        match open(&env, &dest) {
            Ok(db) => {
                let got = rows(&db);
                // nothing copied yet is an empty folder, not a lost database
                let untouched = !has_tables && done.is_err() && got.is_empty();
                assert!(untouched || got == want, "step {budget}: partial data");
            }
            Err(e) => {
                assert!(done.is_err(), "step {budget}: finished, then refused: {e}");
                assert!(e.to_string().contains("never finished"), "{e}");
            }
        }
        if done.is_ok() {
            assert!(budget > 5);
            return;
        }
    }
    panic!("the restore never finished");
}

#[test]
fn a_failed_sync_fails_the_backup_and_it_can_be_run_again() {
    failed_syncs(FailedSync::StaysReadable);
    failed_syncs(FailedSync::Reverts);
}

fn failed_syncs(how: FailedSync) {
    for nth in 1..MOST_STEPS {
        let (m, env) = mem();
        let db = open(&env, "root/db").unwrap();
        let want = fill(&db, 60);
        db.flush().unwrap();
        db.wait_for_background();
        m.fail_sync(nth, how);
        let result = db.backup("root/b");
        if m.clear_fail_sync() {
            assert!(result.is_ok(), "no sync failed, yet {result:?}");
            assert!(nth > 4);
            return;
        }
        if result.is_err() {
            assert!(verify(&env, "root/b").is_err(), "sync {nth}");
            // the engine may need a reopen if it was its own sync that failed
            drop(db);
            let db = open(&env, "root/db").unwrap();
            db.backup("root/b").unwrap();
        }
        assert_eq!(restored(&env, "root/b", "root/a"), want, "sync {nth}");
    }
}

#[test]
fn any_damaged_byte_is_found_before_anything_is_restored() {
    let (m, env) = mem();
    let db = open(&env, "root/db").unwrap();
    fill(&db, 30);
    db.backup("root/b").unwrap();
    drop(db);
    let files: Vec<_> = m
        .image()
        .into_iter()
        .filter(|(p, b)| p.starts_with("root/b") && !b.is_empty())
        .collect();
    assert!(files.len() >= 2);
    for (path, good) in &files {
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 1 << (at % 8);
            m.write_all(path, &bad).unwrap();
            let e = restore(&env, "root/b", "root/a").unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{path:?} {at}: {e}");
        }
        for len in [0, 1, good.len() / 2, good.len() - 1] {
            m.write_all(path, &good[..len]).unwrap();
            assert!(verify(&env, "root/b").is_err(), "{path:?} cut to {len}");
        }
        env.remove_file(path).unwrap();
        assert!(verify(&env, "root/b").is_err(), "{path:?} missing");
        m.write_all(path, good).unwrap();
    }
    assert!(!env.exists(Path::new("root/a")));
    verify(&env, "root/b").unwrap();
}

#[test]
fn a_table_that_is_already_damaged_fails_the_backup() {
    let (m, env) = mem();
    let db = Engine::open_with_options(&env, "root/db", Options::default()).unwrap();
    for i in 0..2000 {
        db.put(&format!("k{i:05}"), &"v".repeat(60)).unwrap();
    }
    db.flush().unwrap();
    db.wait_for_background();
    let path = db.snapshot_for_test().tables[0].path.clone();
    let mut bytes = m.read_all(&path).unwrap();
    bytes[40] ^= 1;
    m.write_all(&path, &bytes).unwrap();
    // opening it doesn't notice: only reading the records does
    SSTable::open(&env, &path).unwrap();
    let e = db.backup("root/b").unwrap_err();
    assert!(e.to_string().contains("can't be backed up"), "{e}");
    assert!(verify(&env, "root/b").is_err());
    let left: Vec<_> = m
        .image()
        .into_keys()
        .filter(|p| p.starts_with("root/b"))
        .collect();
    assert_eq!(left, [PathBuf::from("root/b/LOCK")], "cleaned up");
}

#[test]
fn every_folder_name_is_synced_even_when_an_earlier_try_made_it() {
    let (m, env) = mem();
    let db = open(&env, "root/db").unwrap();
    fill(&db, 30);
    let folders = ["root/new", "root/new/b", "root/new/b/tables"];
    let synced = |m: &MemEnv| {
        let all = m.take_dir_syncs();
        let backup = all.iter().position(|p| p.ends_with(BACKUP_NAME));
        folders.map(|f| all[..backup.unwrap()].contains(&PathBuf::from(f)))
    };
    // made by hand, or by a try that stopped before syncing them
    env.create_dir_all(Path::new("root/new/b/tables")).unwrap();
    m.take_dir_syncs();
    db.backup("root/new/b").unwrap();
    assert_eq!(synced(&m), [true; 3]);
    let folders = ["root/r/new", "root/r/new/db"];
    env.create_dir_all(Path::new("root/r/new")).unwrap();
    restore(&env, "root/new/b", "root/r/new/db").unwrap();
    let all = m.take_dir_syncs();
    for f in folders {
        assert!(all.contains(&PathBuf::from(f)), "{f}: {all:?}");
    }
}

#[test]
fn a_backup_does_not_open_as_an_empty_database() {
    let (_, env) = mem();
    let db = open(&env, "root/db").unwrap();
    fill(&db, 30);
    db.backup("root/b").unwrap();
    let e = open(&env, "root/b").err().unwrap();
    assert!(e.to_string().contains("is a backup"), "{e}");
    assert!(verify(&env, "root/b").is_ok());
}

#[test]
fn a_mac_metadata_file_does_not_make_a_folder_full() {
    let (m, env) = mem();
    let db = open(&env, "root/db").unwrap();
    let want = fill(&db, 30);
    for dir in ["root/b", "root/a"] {
        env.create_dir_all(Path::new(dir)).unwrap();
        let path = format!("{dir}/._LOCK");
        m.write_all(Path::new(&path), b"x").unwrap();
    }
    db.backup("root/b").unwrap();
    assert_eq!(restored(&env, "root/b", "root/a"), want);
}

#[test]
fn a_backup_inside_the_database_is_refused() {
    let (_, env) = mem();
    let db = open(&env, "root/db").unwrap();
    let e = db.backup("root/db/sst-000099.sst").unwrap_err();
    assert!(e.to_string().contains("inside"), "{e}");
    assert!(!env.exists(Path::new("root/db/sst-000099.sst")));
}

#[test]
fn a_refused_folder_is_left_as_it_was() {
    let (m, env) = mem();
    let db = open(&env, "root/db").unwrap();
    env.create_dir_all(Path::new("root/mine")).unwrap();
    m.write_all(Path::new("root/mine/photo"), b"x").unwrap();
    let e = db.backup("root/mine").unwrap_err();
    assert!(e.to_string().contains("not empty"), "{e}");
    assert!(!env.exists(Path::new("root/mine/LOCK")));
}

#[test]
fn the_list_refuses_anything_it_does_not_know() {
    let sha256 = "ab".repeat(32);
    let good = Contents {
        next: 9,
        log: 4,
        tables: vec![Entry {
            id: 7,
            level: 1,
            size: 10,
            sha256,
        }],
    };
    let text = good.encode();
    assert_eq!(Contents::parse(&text), Ok(good));
    let signed = |body: &str| {
        let sum = hex(&crate::crypto::sha256(body.as_bytes()));
        format!("{body}sha256 {sum}\n")
    };
    let head = "youdahedb-backup 1\nnext 9\nlog 4\n";
    assert!(Contents::parse(&signed(head)).is_ok());
    let e = Contents::parse(&signed("youdahedb-backup 2\nbase x\n")).unwrap_err();
    assert!(e.contains("newer version"), "{e}");
    for body in [
        format!("youdahedb-backup 1\nnext 9\nlog {}\n", u64::MAX),
        "youdahedb-backup 1\n".to_owned(),
        "youdahedb-backup 1\nlog 4\nnext 9\n".to_owned(),
        format!("{head}table 9 0 1 x\n"),
        format!("{head}table 1 4 1 x\n"),
        format!("{head}table 1 0 -1 x\n"),
        format!("{head}table 1 0 1\n"),
        format!("{head}table 1 0 1 x\ntable 1 1 1 x\n"),
        format!("{head}folder x\n"),
    ] {
        assert!(Contents::parse(&signed(&body)).is_err(), "{body}");
    }
    for text in [
        "",
        "\n",
        "youdahedb-backup 1",
        "youdahedb-backup 1\n",
        "hello\nworld\n",
    ] {
        assert!(Contents::parse(text).is_err(), "{text:?}");
    }
}

// ── QA (#48) ──

// Damage to a table that is already open, so only the backup's own reading
// can find it. Nothing may be copied quietly.
#[test]
fn qa_every_damaged_byte_of_a_live_table_fails_the_backup() {
    let (m, env) = mem();
    let db = open(&env, "root/db").unwrap();
    fill(&db, 60);
    db.flush().unwrap();
    db.wait_for_background();
    let paths: Vec<PathBuf> = db
        .snapshot_for_test()
        .tables
        .iter()
        .map(|t| t.path.clone())
        .collect();
    for path in &paths {
        let good = m.read_all(path).unwrap();
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 1 << (at % 8);
            m.write_all(path, &bad).unwrap();
            let e = db
                .backup("root/b")
                .expect_err(&format!("{path:?} byte {at}"));
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(e.to_string().contains(name), "byte {at}: {e}");
            assert!(verify(&env, "root/b").is_err());
        }
        m.write_all(path, &good).unwrap();
    }
    db.backup("root/b").unwrap();
}

// Restores a backup made of copies of one real table, listed by `forge` with
// correct checksums. Refusing is fine, before `dest` is made. If it is
// accepted, it must open and keep what is written to it.
fn qa_forged(forge: impl FnOnce(&mut Contents)) {
    let (m, env) = mem();
    let db = open(&env, "root/db").unwrap();
    fill(&db, 200);
    db.flush().unwrap();
    db.compact().unwrap();
    db.backup("root/b").unwrap();
    drop(db);
    let mut list = Contents::read(&env, Path::new("root/b")).unwrap();
    let bytes = m
        .read_all(&copy_path(Path::new("root/b"), list.tables[0].id))
        .unwrap();
    list.tables.truncate(1);
    forge(&mut list);
    for t in &list.tables {
        m.write_all(&copy_path(Path::new("root/b"), t.id), &bytes)
            .unwrap();
    }
    m.write_all(Path::new("root/b/BACKUP"), list.encode().as_bytes())
        .unwrap();
    if restore(&env, "root/b", "root/a").is_err() {
        assert!(!env.exists(Path::new("root/a")), "refused, but made dest");
        return;
    }
    let db = open(&env, "root/a").expect("restore said it worked, but it won't open");
    let mut acked = rows(&db);
    for i in 0..3 {
        let key = format!("new{i}");
        if db.put(&key, "x").is_ok() {
            acked.insert(key, "x".into());
        }
        let _ = db.flush();
    }
    let _ = db.compact();
    drop(db);
    let db = open(&env, "root/a").expect("won't reopen after writes");
    // keys only, so a failure is readable
    let (got, want) = (rows(&db), acked);
    let lost: Vec<_> = want.keys().filter(|k| !got.contains_key(*k)).collect();
    assert!(lost.is_empty(), "lost acknowledged writes: {lost:?}");
    assert!(got == want);
}

fn qa_copies(list: &mut Contents, level: u8, ids: std::ops::Range<u64>) {
    let base = list.tables[0].clone();
    list.tables = ids
        .map(|id| Entry {
            id,
            level,
            ..base.clone()
        })
        .collect();
}

#[test]
fn qa_a_forged_list_of_ordinary_numbers_restores() {
    qa_forged(|list| {
        qa_copies(list, 0, 2..8);
        list.next = 8;
        list.log = 1_000_000;
    });
}

#[test]
fn qa_a_forged_next_id_never_destroys_the_restored_database() {
    qa_forged(|list| {
        qa_copies(list, 0, 2..8);
        list.next = u64::MAX;
    });
}

#[test]
fn qa_a_forged_log_number_never_loses_writes() {
    qa_forged(|list| list.log = u64::MAX);
}

#[test]
fn qa_overlapping_tables_below_l0_are_refused_by_restore() {
    qa_forged(|list| {
        qa_copies(list, 1, 2..4);
        list.next = 8;
    });
}

// Checksums would match, and a get could still miss keys that are there.
#[test]
fn a_table_with_its_keys_out_of_order_is_refused() {
    let (_, env) = mem();
    let path = Path::new("root/t");
    for (keys, ok) in [
        (["a", "b", "c"], true),
        (["a", "c", "b"], false),
        (["a", "b", "b"], false),
    ] {
        let entries = keys.into_iter().map(|k| Ok((k, Some("v"))));
        SSTable::write_sorted(&env, entries, path).unwrap();
        assert_eq!(check_table(&env, path).is_ok(), ok, "{keys:?}");
    }
}
