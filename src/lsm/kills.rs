//! A process kill leaves unsynced writes readable; a later power loss takes
//! them away. Here the process is killed at every write of a workload, and
//! the power goes at every write of the restart that follows, or after it.
use super::*;
use crate::env::dying::{Dying, DyingEnv};
use crate::env::mem::MemEnv;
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

/// Everything that went wrong for `ops`, one line per case.
fn sweep(ops: &[Op], memtable_size: usize) -> Vec<String> {
    let after: Op = ("after".into(), Some("restart".into()));
    let mut keys = ops.to_vec();
    keys.push(after.clone());
    let mut wrong = Vec::new();
    for first in 0.. {
        let mut finished = false;
        for second in 0.. {
            let m = mem();
            let (d, env) = dying(&m, first, true);
            let mut acked: Model = keys.iter().map(|(k, _)| (k.clone(), None)).collect();
            let mut flight = None;
            if let Ok(mut db) = open(&env, memtable_size) {
                for op in ops {
                    if write(&mut db, op).is_err() {
                        flight = Some(op.clone());
                        break;
                    }
                    acked.insert(op.0.clone(), op.1.clone());
                }
            }
            finished = !d.dead.load(Ordering::SeqCst);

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
            let ctx = format!("killed at {first}, power lost at {second}");
            match open(&clean, memtable_size).and_then(|db| read(&db, &keys)) {
                Err(e) => wrong.push(format!("{ctx}: won't open: {e}")),
                Ok(got) => {
                    for (k, v) in &got {
                        let may = flight.as_ref().is_some_and(|f| f.0 == *k && f.1 == *v)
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

#[test]
fn a_kill_then_a_power_loss_loses_nothing_from_the_log() {
    none(sweep(
        &[op(1, Some(3)), op(2, Some(4)), op(1, None), op(3, Some(5))],
        1 << 20,
    ));
}

#[test]
fn a_kill_then_a_power_loss_around_a_log_rotation_loses_nothing() {
    // SEGMENT_MAX is 4 KiB here, so these span three segments
    let ops: Vec<Op> = (0..7).map(|k| op(k, Some(1500 + k))).collect();
    none(sweep(&ops, 1 << 20));
}

#[test]
fn a_kill_then_a_power_loss_around_flushes_and_compaction_loses_nothing() {
    let ops: Vec<Op> = (0..12)
        .map(|i| op(i % 5, (i % 4 != 3).then_some(20 + i)))
        .collect();
    none(sweep(&ops, 40));
}
