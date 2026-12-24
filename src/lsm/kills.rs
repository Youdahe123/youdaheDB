//! A process kill leaves unsynced writes readable; a later power loss takes
//! them away. Here the process is killed at every write of a workload, and
//! the power goes at every write of the restart that follows, or after it.
//!
//! A sync that fails does the same more quietly (#211): the bytes stay
//! readable, and syncing them again succeeds without storing them. So the
//! second sweep fails every sync of the workload in turn instead.
use super::*;
use crate::env::dying::{Dying, DyingEnv};
use crate::env::mem::{FailedSync, MemEnv};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

type Model = BTreeMap<String, Option<String>>;
type Op = (String, Option<String>);

fn mem() -> Arc<MemEnv> {
    let m = Arc::new(MemEnv::new(7));
    let env: EnvRef = m.clone();
    env.create_dir_all(Path::new("root")).unwrap();
    m
}

fn dying(m: &Arc<MemEnv>, budget: u64, kill_only: bool) -> (Arc<Dying>, EnvRef) {
    let d = Dying::new(m, budget);
    d.kill_only.store(kill_only, Ordering::SeqCst);
    let env: EnvRef = Arc::new(DyingEnv(d.clone()));
    (d, env)
}

fn open(env: &EnvRef, memtable_size: usize) -> io::Result<LsmTree> {
    let opts = Options {
        l0_trigger: 2,
        memtable_size,
        ..Options::default()
    };
    LsmTree::open_with_env(env, "root/db", opts)
}

fn write(db: &mut LsmTree, (key, value): &Op) -> io::Result<()> {
    match value {
        Some(v) => db.put(key, v),
        None => db.delete(key),
    }
}

fn read(db: &LsmTree, ops: &[Op]) -> io::Result<Model> {
    ops.iter()
        .map(|(k, _)| Ok((k.clone(), db.get(k)?)))
        .collect()
}

/// What goes wrong at the nth step of the first process.
#[derive(Clone, Copy)]
enum First {
    Killed,
    SyncFails(FailedSync),
}

/// Everything that went wrong for `ops`, one line per case.
fn sweep(ops: &[Op], memtable_size: usize, how: First) -> Vec<String> {
    let after: Op = ("after".into(), Some("restart".into()));
    let mut keys = ops.to_vec();
    keys.push(after.clone());
    let mut wrong = Vec::new();
    for first in 0.. {
        let mut finished = false;
        for second in 0.. {
            let m = mem();
            let (d, env) = match how {
                First::Killed => dying(&m, first, true),
                First::SyncFails(after) => {
                    m.fail_sync(first + 1, after);
                    dying(&m, u64::MAX, true)
                }
            };
            let mut acked: Model = keys.iter().map(|(k, _)| (k.clone(), None)).collect();
            let mut flight: Vec<Op> = Vec::new();
            if let Ok(mut db) = open(&env, memtable_size) {
                for op in ops {
                    if write(&mut db, op).is_err() {
                        flight.push(op.clone());
                        if d.dead.load(Ordering::SeqCst) {
                            break;
                        }
                        // still running, so it carries on with the next one
                        continue;
                    }
                    flight.retain(|f| f.0 != op.0);
                    acked.insert(op.0.clone(), op.1.clone());
                }
            }
            finished = match how {
                First::Killed => !d.dead.load(Ordering::SeqCst),
                First::SyncFails(_) => m.clear_fail_sync(),
            };

            // the restart: it shows its data, then saves one more value
            let (d, env) = dying(&m, second, false);
            let mut shown = None;
            if let Ok(mut db) = open(&env, memtable_size) {
                shown = read(&db, &keys).ok();
                if write(&mut db, &after).is_ok() {
                    acked.insert(after.0.clone(), after.1.clone());
                }
            }
            let restarted = !d.dead.load(Ordering::SeqCst);
            m.crash();

            let clean: EnvRef = m.clone();
            let ctx = match how {
                First::Killed => format!("killed at {first}, power lost at {second}"),
                First::SyncFails(after) => {
                    format!("sync {first} failed ({after:?}), power lost at {second}")
                }
            };
            match open(&clean, memtable_size).and_then(|db| read(&db, &keys)) {
                Err(e) => wrong.push(format!("{ctx}: won't open: {e}")),
                Ok(got) => {
                    for (k, v) in &got {
                        let may = flight.iter().any(|f| f.0 == *k && f.1 == *v)
                            || (*k == after.0 && *v == after.1);
                        if *v != acked[k] && !may {
                            wrong.push(format!("{ctx}: lost {k}: {v:?}, not {:?}", acked[k]));
                        }
                        let seen = shown.as_ref().map(|s| &s[k]);
                        if *k != after.0 && seen.is_some_and(|s| s != v) {
                            wrong.push(format!("{ctx}: showed {k} as {seen:?}, then {v:?}"));
                        }
                    }
                }
            }
            if restarted {
                break;
            }
        }
        if finished {
            break;
        }
    }
    wrong
}

fn none(wrong: Vec<String>) {
    let n = wrong.len();
    assert!(
        n == 0,
        "{n} cases, such as:\n{}",
        wrong[..n.min(12)].join("\n")
    );
}

fn op(k: usize, v: Option<usize>) -> Op {
    (format!("k{k}"), v.map(|len| "v".repeat(len)))
}

fn log_only() -> Vec<Op> {
    vec![op(1, Some(3)), op(2, Some(4)), op(1, None), op(3, Some(5))]
}

// SEGMENT_MAX is 4 KiB here, so these span three segments
fn rotations() -> Vec<Op> {
    (0..7).map(|k| op(k, Some(1500 + k))).collect()
}

// with a 40-byte memtable
fn flushes() -> Vec<Op> {
    (0..12)
        .map(|i| op(i % 5, (i % 4 != 3).then_some(20 + i)))
        .collect()
}

#[test]
fn a_kill_then_a_power_loss_loses_nothing_from_the_log() {
    none(sweep(&log_only(), 1 << 20, First::Killed));
}

#[test]
fn a_kill_then_a_power_loss_around_a_log_rotation_loses_nothing() {
    none(sweep(&rotations(), 1 << 20, First::Killed));
}

#[test]
fn a_kill_then_a_power_loss_around_flushes_and_compaction_loses_nothing() {
    none(sweep(&flushes(), 40, First::Killed));
}

fn failed_syncs(ops: &[Op], memtable_size: usize) {
    for after in [FailedSync::StaysReadable, FailedSync::Reverts] {
        none(sweep(ops, memtable_size, First::SyncFails(after)));
    }
}

#[test]
fn a_failed_sync_then_a_power_loss_loses_nothing_from_the_log() {
    failed_syncs(&log_only(), 1 << 20);
}

#[test]
fn a_failed_sync_then_a_power_loss_around_a_log_rotation_loses_nothing() {
    failed_syncs(&rotations(), 1 << 20);
}

#[test]
fn a_failed_sync_then_a_power_loss_around_flushes_and_compaction_loses_nothing() {
    failed_syncs(&flushes(), 40);
}

// The next log is made while the old one still works, so a full disk only
// fails the write that needed it.
#[test]
fn a_rotation_on_a_full_disk_can_be_retried() {
    let m = mem();
    let env: EnvRef = m.clone();
    let mut db = open(&env, 1 << 20).unwrap();
    db.put("big", &"v".repeat(5000)).unwrap();
    m.set_full(true);
    assert!(db.put("k", "refused").is_err());
    m.set_full(false);
    db.put("k", "saved").unwrap();
    m.crash();
    let db = open(&env, 1 << 20).unwrap();
    assert_eq!(db.get("k").unwrap().as_deref(), Some("saved"));
    assert_eq!(db.get("big").unwrap().map(|v| v.len()), Some(5000));
}

// Opening writes a copy of the newest log, so it needs room for one. Without
// it the open fails, says so, and leaves every file as it was.
#[test]
fn opening_on_a_full_disk_fails_and_changes_nothing() {
    let m = mem();
    let env: EnvRef = m.clone();
    let mut db = open(&env, 1 << 20).unwrap();
    db.put("k", "v").unwrap();
    drop(db);
    let before = m.image();
    m.set_full(true);
    let e = open(&env, 1 << 20).err().expect("opened on a full disk");
    assert_eq!(e.kind(), io::ErrorKind::StorageFull);
    assert!(e.to_string().contains("bytes free"), "{e}");
    assert_eq!(m.image(), before);
    m.set_full(false);
    let db = open(&env, 1 << 20).unwrap();
    assert_eq!(db.get("k").unwrap().as_deref(), Some("v"));
}

#[test]
fn a_copy_left_by_a_failed_open_is_deleted() {
    let m = mem();
    let env: EnvRef = m.clone();
    drop(open(&env, 1 << 20).unwrap());
    for name in ["wal-000000.log.tmp", "wal-000007.log.tmp", "data.wal.tmp"] {
        m.write_all(&Path::new("root/db").join(name), b"half a co")
            .unwrap();
    }
    drop(open(&env, 1 << 20).unwrap());
    let left: Vec<_> = m.image().into_keys().collect();
    assert!(
        !left.iter().any(|p| p.to_string_lossy().ends_with(".tmp")),
        "{left:?}"
    );
}

// The next log's name may or may not have reached the disk. If it did, it is
// the newest at the next open, so the old one must be left with a clean end.
#[test]
fn a_log_whose_successor_may_exist_takes_no_more_writes() {
    let m = mem();
    let env: EnvRef = m.clone();
    let mut db = open(&env, 1 << 20).unwrap();
    db.put("k", "saved").unwrap();
    // the new log's own sync works, the directory's doesn't
    m.fail_sync(2, FailedSync::StaysReadable);
    assert!(db.rotate_wal().is_err());
    assert!(!m.clear_fail_sync());
    assert!(db.put("k", "refused").is_err());
    drop(db);
    let mut db = open(&env, 1 << 20).unwrap();
    assert_eq!(db.get("k").unwrap().as_deref(), Some("saved"));
    db.put("k", "later").unwrap();
    m.crash();
    let db = open(&env, 1 << 20).unwrap();
    assert_eq!(db.get("k").unwrap().as_deref(), Some("later"));
}

// The manifest's last edit may be readable but lost, like a log's last write.
// Adopting a table appends another edit. If that one landed behind the lost
// one, a power loss would leave a hole with an intact edit after it, which
// reads as damage, so the manifest is rewritten first.
#[test]
fn adopting_a_table_after_a_lost_manifest_edit_survives_a_power_loss() {
    for cut in 0.. {
        let m = mem();
        let env: EnvRef = m.clone();
        let mut db = open(&env, 1 << 20).unwrap();
        db.put("k", "v").unwrap();
        db.flush().unwrap();
        let next = db.manifest.version().next;
        m.fail_sync(1, FailedSync::StaysReadable);
        let lost = Edit {
            add: vec![],
            del: vec![],
            next,
            log: None,
            rsv: None,
        };
        assert!(db.manifest.append(&lost).is_err());
        drop(db);
        // a flush that was renamed into place but never committed
        let dir = Path::new("root/db");
        let table = m.read_all(&dir.join(sst_name(next - 1))).unwrap();
        m.write_all(&dir.join(sst_name(next)), &table).unwrap();

        let (d, dying_env) = dying(&m, cut, false);
        drop(open(&dying_env, 1 << 20));
        let restarted = !d.dead.load(Ordering::SeqCst);
        m.crash();
        let db = open(&env, 1 << 20).unwrap_or_else(|e| panic!("power lost at {cut}: {e}"));
        assert_eq!(db.get("k").unwrap().as_deref(), Some("v"));
        if restarted {
            break;
        }
    }
}
