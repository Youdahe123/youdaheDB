//! A process kill leaves unsynced writes readable; a later power loss takes
//! them away. Here the first happens at every write of a workload and the
//! second at every write of the recovery that follows.
use super::*;
use std::sync::atomic::Ordering;

fn dying(m: &Arc<MemEnv>, budget: u64, kill_only: bool) -> (Arc<Dying>, EnvRef) {
    let d = Dying::new(m, budget);
    d.kill_only.store(kill_only, Ordering::SeqCst);
    let env: EnvRef = Arc::new(DyingEnv(d.clone()));
    (d, env)
}

/// Runs `ops` in a process killed at its `budget`-th write. Returns what was
/// acknowledged, and what the operation in flight would have made of it.
fn killed(m: &Arc<MemEnv>, ops: &[Op], budget: u64) -> (Model, Option<(Op, Model)>) {
    let (_, env) = dying(m, budget, true);
    let mut acked = Model::default();
    let Ok(mut s) = RaftStorage::open(&env, dir(), ID) else {
        return (acked, None);
    };
    s.set_segment_bytes(160);
    for op in ops {
        let post = apply(&acked, op);
        if run(&mut s, op).is_err() {
            return (acked, Some((op.clone(), post)));
        }
        acked = post;
    }
    (acked, None)
}

/// The recovery after the kill is itself cut short at each of its writes, by
/// a power loss or (`kill_only`) by a second kill with the power loss later.
fn sweep(kill_only: bool) -> Vec<String> {
    let mut lost = Vec::new();
    for seed in [21, 22] {
        let ops = workload(seed);
        for first in 0..=ticks_for(seed, &ops) {
            for second in 0.. {
                let m = mem(seed);
                let (acked, flight) = killed(&m, &ops, first);
                let (_, env) = dying(&m, second, kill_only);
                let recovered = RaftStorage::open(&env, dir(), ID).map(|s| read_model(&s));
                if recovered.is_err() && kill_only {
                    // a third process recovers, and then the power goes
                    drop(open(&m));
                }
                m.crash();
                let ctx = format!("seed {seed}, killed at {first}, recovery cut at {second}");
                let got = match RaftStorage::open(&eref(&m), dir(), ID) {
                    Ok(s) => read_model(&s),
                    Err(e) => {
                        lost.push(format!("{ctx}: won't open: {e}"));
                        break;
                    }
                };
                let fine = match &flight {
                    Some((op, post)) => allowed(&acked, post, op, &got),
                    None => got == acked,
                };
                if !fine {
                    lost.push(format!(
                        "{ctx}, during {flight:?}: {got:?}, acked {acked:?}"
                    ));
                }
                if let Ok(seen) = recovered {
                    if seen != got {
                        lost.push(format!("{ctx}: recovery showed {seen:?}, then {got:?}"));
                    }
                    break; // past the last write of the recovery
                }
            }
        }
    }
    lost
}

fn none_lost(lost: Vec<String>) {
    assert!(lost.is_empty(), "{} cases, first: {}", lost.len(), lost[0]);
}

#[test]
fn qa_a_kill_then_a_power_loss_at_any_write_of_the_recovery_loses_nothing_acknowledged() {
    none_lost(sweep(false));
}

#[test]
fn qa_two_kills_then_a_power_loss_lose_nothing_acknowledged() {
    none_lost(sweep(true));
}

/// The smallest case the sweep above finds. `truncate_from(3)` copies entries
/// 1 and 2 to a new segment and dies before that copy's fsync; recovery must
/// not durably remove the originals while the copy is only in the page cache.
#[test]
fn qa_recovery_makes_an_override_durable_before_it_removes_what_it_replaces() {
    let three = [e(1, 1, "a"), e(1, 2, "b"), e(1, 3, "c")];
    let setup = |m: &Arc<MemEnv>, budget| {
        let mut s = open(m);
        s.set_hard_state(hs(1, None)).unwrap();
        s.append(&three).unwrap();
        drop(s);
        let (d, env) = dying(m, u64::MAX, true);
        let mut s = RaftStorage::open(&env, dir(), ID).unwrap();
        *d.budget.lock().unwrap() = budget;
        s.truncate_from(3).is_ok()
    };
    let mut lost = Vec::new();
    for first in 0.. {
        if setup(&mem(90), first) {
            break;
        }
        for second in 0.. {
            let m = mem(90);
            setup(&m, first);
            let (_, env) = dying(&m, second, false);
            let done = RaftStorage::open(&env, dir(), ID).is_ok();
            m.crash();
            let got = all(&open(&m));
            if got.len() < 2 || got[..2] != three[..2] {
                lost.push((first, second, got));
            }
            if done {
                break;
            }
        }
    }
    assert!(lost.is_empty(), "(kill, power loss, log left): {lost:?}");
}

/// A truncation killed at any write, recovered, then a second truncation that
/// is acknowledged: a power loss must not bring back what either one cut, nor
/// leave a segment that no longer fits the log.
#[test]
fn qa_a_truncation_after_a_killed_one_survives_a_power_loss() {
    for budget in 0.. {
        let mut finished = false;
        for cut in [1, 2] {
            let m = mem(91);
            let mut s = open(&m);
            s.set_hard_state(hs(1, None)).unwrap();
            s.append(&[e(1, 1, "a")]).unwrap();
            s.append(&[e(1, 2, "b"), e(1, 3, "c"), e(1, 4, "d")])
                .unwrap();
            drop(s);
            let (d, env) = dying(&m, u64::MAX, true);
            let mut s = RaftStorage::open(&env, dir(), ID).unwrap();
            *d.budget.lock().unwrap() = budget;
            finished = s.truncate_from(4).is_ok();
            drop(s);

            let mut s = open(&m);
            s.truncate_from(cut).unwrap();
            drop(s);
            m.crash();
            let s = RaftStorage::open(&eref(&m), dir(), ID)
                .unwrap_or_else(|e| panic!("killed at {budget}, cut at {cut}: {e}"));
            assert_eq!(s.last_index(), cut - 1, "killed at {budget}, cut at {cut}");
        }
        if finished {
            break;
        }
    }
}
