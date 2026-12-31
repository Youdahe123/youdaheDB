#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use super::*;
use crate::env::dying::{Dying, DyingEnv};
use crate::env::{Env, MemEnv};
use std::sync::Arc;

fn mem(seed: u64) -> Arc<MemEnv> {
    Arc::new(MemEnv::new(seed))
}

fn eref(m: &Arc<MemEnv>) -> EnvRef {
    m.clone()
}

const ID: NodeId = 1;

fn dir() -> &'static Path {
    Path::new("node")
}

fn e(term: Term, index: Index, data: &str) -> Entry {
    Entry {
        term,
        index,
        data: data.as_bytes().to_vec(),
    }
}

fn hs(term: Term, voted_for: Option<NodeId>) -> HardState {
    HardState { term, voted_for }
}

fn all(s: &RaftStorage) -> Vec<Entry> {
    if s.last_index() < s.first_index() {
        return Vec::new();
    }
    s.entries(s.first_index(), s.last_index() + 1, usize::MAX)
        .unwrap()
}

fn open(m: &Arc<MemEnv>) -> RaftStorage {
    RaftStorage::open(&eref(m), dir(), ID).unwrap()
}

fn kind(r: io::Result<()>) -> io::ErrorKind {
    r.unwrap_err().kind()
}

#[test]
fn a_new_node_starts_at_term_zero_with_an_empty_log() {
    let m = mem(1);
    let s = open(&m);
    assert_eq!(s.hard_state(), HardState::default());
    assert_eq!((s.first_index(), s.last_index(), s.last_term()), (1, 0, 0));
    assert_eq!(s.term_at(0), Some(0));
    assert_eq!(s.term_at(1), None);
    // the state file went down before anything else
    m.crash();
    assert_eq!(open(&m).hard_state(), HardState::default());
}

#[test]
fn term_vote_and_entries_survive_a_crash() {
    let m = mem(2);
    let mut s = open(&m);
    s.set_hard_state(hs(3, Some(7))).unwrap();
    s.append(&[e(1, 1, "a"), e(2, 2, "bb")]).unwrap();
    s.append(&[e(3, 3, "")]).unwrap();
    drop(s);
    m.crash();
    let s = open(&m);
    assert_eq!(s.hard_state(), hs(3, Some(7)));
    assert_eq!(all(&s), vec![e(1, 1, "a"), e(2, 2, "bb"), e(3, 3, "")]);
    assert_eq!(
        (s.last_index(), s.last_term(), s.term_at(2)),
        (3, 3, Some(2))
    );
}

#[test]
fn storage_refuses_to_vote_twice_or_go_back_a_term() {
    let m = mem(3);
    let mut s = open(&m);
    s.set_hard_state(hs(2, None)).unwrap();
    s.set_hard_state(hs(2, Some(1))).unwrap();
    s.set_hard_state(hs(2, Some(1))).unwrap(); // the same vote again is fine
    assert_eq!(
        kind(s.set_hard_state(hs(2, Some(9)))),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        kind(s.set_hard_state(hs(2, None))),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        kind(s.set_hard_state(hs(1, None))),
        io::ErrorKind::InvalidInput
    );
    s.set_hard_state(hs(5, Some(9))).unwrap(); // a new term is a new vote
    drop(s);
    m.crash();
    let mut s = open(&m);
    assert_eq!(s.hard_state(), hs(5, Some(9)));
    // the guard holds across a restart too
    assert_eq!(
        kind(s.set_hard_state(hs(5, Some(1)))),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn append_refuses_gaps_falling_terms_and_unpersisted_terms() {
    let m = mem(4);
    let mut s = open(&m);
    s.set_hard_state(hs(3, None)).unwrap();
    s.append(&[e(2, 1, "x")]).unwrap();
    let bad: [&[Entry]; 5] = [
        &[e(2, 3, "gap")],
        &[e(2, 1, "again")],
        &[e(1, 2, "lower")],
        &[e(4, 2, "future")],
        &[e(3, 2, "ok"), e(2, 3, "falls")],
    ];
    for b in bad {
        assert_eq!(kind(s.append(b)), io::ErrorKind::InvalidInput, "{b:?}");
    }
    assert_eq!(
        all(&s),
        vec![e(2, 1, "x")],
        "a refused append writes nothing"
    );
    s.append(&[]).unwrap();
    s.append(&[e(3, 2, "y")]).unwrap();
}

#[test]
fn entries_honors_max_bytes_but_returns_at_least_one() {
    let m = mem(5);
    let mut s = open(&m);
    s.set_hard_state(hs(1, None)).unwrap();
    s.append(&[e(1, 1, "aaaa"), e(1, 2, "bbbb"), e(1, 3, "cccc")])
        .unwrap();
    assert_eq!(s.entries(1, 4, 0).unwrap().len(), 1);
    // each takes 20 bytes of header and 4 of data
    assert_eq!(s.entries(1, 4, 47).unwrap().len(), 1);
    assert_eq!(s.entries(1, 4, 48).unwrap().len(), 2);
    assert_eq!(s.entries(2, 3, 100).unwrap(), vec![e(1, 2, "bbbb")]);
    for (lo, hi) in [(0, 2), (2, 2), (3, 5), (4, 5)] {
        assert!(s.entries(lo, hi, 100).is_err(), "[{lo}, {hi})");
    }
}

fn filled(m: &Arc<MemEnv>, segment_bytes: u64) -> RaftStorage {
    let mut s = open(m);
    s.set_segment_bytes(segment_bytes);
    s.set_hard_state(hs(2, None)).unwrap();
    // frames: [1,2,3] [4] [5,6] [7,8,9]
    s.append(&[e(1, 1, "a"), e(1, 2, "b"), e(1, 3, "c")])
        .unwrap();
    s.append(&[e(1, 4, "d")]).unwrap();
    s.append(&[e(2, 5, "e"), e(2, 6, "f")]).unwrap();
    s.append(&[e(2, 7, "g"), e(2, 8, "h"), e(2, 9, "i")])
        .unwrap();
    s
}

#[test]
fn truncation_at_every_index_is_durable_and_appendable() {
    for segment_bytes in [SEGMENT_BYTES, 1] {
        for at in 1..=10 {
            let m = mem(6);
            let mut s = filled(&m, segment_bytes);
            let before = all(&s);
            s.truncate_from(at).unwrap();
            assert_eq!(s.last_index(), at - 1);
            s.append(&[e(2, at, "new")]).unwrap();
            drop(s);
            m.crash();
            let mut s = open(&m);
            let mut want: Vec<Entry> = before[..at as usize - 1].to_vec();
            want.push(e(2, at, "new"));
            assert_eq!(all(&s), want, "segments {segment_bytes}, truncate at {at}");
            // and it keeps working after the restart
            s.append(&[e(2, at + 1, "more")]).unwrap();
        }
    }
}

#[test]
fn small_segments_roll_over() {
    let m = mem(7);
    let s = filled(&m, 1);
    assert_eq!(s.segment_count(), 4, "one frame per segment");
    drop(s);
    m.crash();
    assert_eq!(all(&open(&m)).len(), 9);
}

#[test]
fn append_after_skips_matches_and_cuts_at_the_first_conflict() {
    let m = mem(8);
    let mut s = filled(&m, SEGMENT_BYTES);
    s.set_hard_state(hs(3, None)).unwrap();
    // a late duplicate of entries already held cuts nothing
    s.append_after(4, &[e(2, 5, "e")]).unwrap();
    assert_eq!(s.last_index(), 9);
    // a conflict at 6 drops 6..9 and appends
    s.append_after(5, &[e(2, 6, "f"), e(3, 7, "new")]).unwrap();
    assert_eq!(s.last_index(), 7);
    assert_eq!(s.term_at(7), Some(3));
    // an empty heartbeat changes nothing
    s.append_after(7, &[]).unwrap();
    assert_eq!(kind(s.append_after(8, &[])), io::ErrorKind::InvalidInput);
    assert_eq!(
        kind(s.append_after(1, &[e(3, 5, "gap")])),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn a_missing_state_file_with_a_log_is_refused() {
    let m = mem(9);
    drop(filled(&m, SEGMENT_BYTES));
    m.remove_file(&dir().join("state")).unwrap();
    let err = RaftStorage::open(&eref(&m), dir(), ID).unwrap_err();
    assert!(err.to_string().contains("vote twice"), "{err}");
}

#[test]
fn a_stale_state_tmp_is_removed_and_the_old_state_kept() {
    let m = mem(10);
    let mut s = open(&m);
    s.set_hard_state(hs(4, Some(2))).unwrap();
    drop(s);
    let mut f = m.create_truncate(&dir().join("state.tmp")).unwrap();
    f.write_all(b"half a state").unwrap();
    drop(f);
    let s = open(&m);
    assert_eq!(s.hard_state(), hs(4, Some(2)));
    assert!(!m.exists(&dir().join("state.tmp")));
}

fn seg_path(m: &Arc<MemEnv>) -> PathBuf {
    let mut segs: Vec<PathBuf> = m
        .read_dir(dir())
        .unwrap()
        .into_iter()
        .filter(|p| p.extension().is_some_and(|x| x == "seg"))
        .collect();
    segs.sort();
    segs.pop().unwrap()
}

fn poke(m: &Arc<MemEnv>, path: &Path, at: u64, byte: u8) {
    let mut f = m.open_rw(path).unwrap();
    f.seek(SeekFrom::Start(at)).unwrap();
    f.write_all(&[byte]).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn a_tear_inside_the_last_frame_drops_that_frame_whole() {
    // The OS may write a frame's pages in any order, so the middle of the
    // last frame can be garbage while its end looks fine. It was never
    // acknowledged, so recovery drops all of it.
    let m = mem(11);
    let mut s = open(&m);
    s.set_hard_state(hs(1, None)).unwrap();
    s.append(&[e(1, 1, "kept")]).unwrap();
    s.append(&[e(1, 2, "xxxx"), e(1, 3, "yyyy"), e(1, 4, "zzzz")])
        .unwrap();
    drop(s);
    let p = seg_path(&m);
    let len = m.open_read(&p).unwrap().len().unwrap();
    poke(&m, &p, len - 20, b'!');
    let mut s = open(&m);
    assert_eq!(all(&s), vec![e(1, 1, "kept")]);
    s.append(&[e(1, 2, "again")]).unwrap();
    drop(s);
    assert_eq!(all(&open(&m)).len(), 2);
}

#[test]
fn damage_before_an_intact_frame_is_corruption_not_a_reset() {
    let m = mem(12);
    let mut s = open(&m);
    s.set_hard_state(hs(1, None)).unwrap();
    s.append(&[e(1, 1, "first")]).unwrap();
    s.append(&[e(1, 2, "second")]).unwrap();
    drop(s);
    poke(&m, &seg_path(&m), SEG_HEADER + FRAME_HEAD as u64 + 2, 0xFF);
    let err = RaftStorage::open(&eref(&m), dir(), ID).unwrap_err();
    assert!(Corruption::of(&err).is_some(), "{err}");
}

#[test]
fn a_damaged_state_file_is_corruption() {
    let m = mem(13);
    let mut s = open(&m);
    s.set_hard_state(hs(9, Some(1))).unwrap();
    drop(s);
    poke(&m, &dir().join("state"), 13, 0xFF);
    let err = RaftStorage::open(&eref(&m), dir(), ID).unwrap_err();
    assert!(Corruption::of(&err).is_some(), "{err}");
}

#[test]
fn a_failed_write_poisons_until_restart() {
    let m = mem(14);
    drop(open(&m));
    let dying = Dying::new(&m, u64::MAX);
    let env: EnvRef = Arc::new(DyingEnv(dying.clone()));
    let mut s = RaftStorage::open(&env, dir(), ID).unwrap();
    // die on the very next mutating call
    *dying.budget.lock().unwrap() = 0;
    assert!(s.set_hard_state(hs(1, None)).is_err());
    let err = s.append(&[]).unwrap_err();
    assert!(err.to_string().contains("restart"), "{err}");
}

// ---- crash at every step, and a random model ----

#[derive(Clone, Debug)]
enum Op {
    Hard(HardState),
    Append(Vec<Entry>),
    Truncate(Index),
    AppendAfter(Index, Vec<Entry>),
}

#[derive(Clone, Default, PartialEq, Debug)]
struct Model {
    hard: HardState,
    log: Vec<Entry>,
}

fn rng(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn data(r: &mut u64) -> String {
    let n = (rng(r) % 24) as usize;
    let c = (b'a' + (rng(r) % 26) as u8) as char;
    c.to_string().repeat(n)
}

// a valid next operation for the model
fn next_op(model: &Model, r: &mut u64) -> Op {
    let last = model.log.len() as u64;
    let term = model.hard.term;
    match rng(r) % 10 {
        0 | 1 => {
            let bump = rng(r) % 2;
            let vote = if bump == 0 && model.hard.voted_for.is_some() {
                model.hard.voted_for
            } else {
                Some(rng(r) % 3)
            };
            Op::Hard(hs(term + bump, vote))
        }
        2 if last > 0 => Op::Truncate(1 + rng(r) % (last + 1)),
        3 | 4 if term > 0 => {
            let prev = rng(r) % (last + 1);
            let n = rng(r) % 4;
            Op::AppendAfter(
                prev,
                (0..n).map(|k| e(term, prev + 1 + k, &data(r))).collect(),
            )
        }
        _ if term > 0 => {
            let n = 1 + rng(r) % 4;
            Op::Append((0..n).map(|k| e(term, last + 1 + k, &data(r))).collect())
        }
        _ => Op::Hard(hs(term + 1, None)),
    }
}

fn apply(model: &Model, op: &Op) -> Model {
    let mut m = model.clone();
    match op {
        Op::Hard(h) => m.hard = *h,
        Op::Append(es) => m.log.extend(es.iter().cloned()),
        Op::Truncate(i) => m.log.truncate(*i as usize - 1),
        Op::AppendAfter(_, es) => {
            if let Some(k) = es
                .iter()
                .position(|x| m.log.get(x.index as usize - 1).map(|y| y.term) != Some(x.term))
            {
                m.log.truncate(es[k].index as usize - 1);
                m.log.extend(es[k..].iter().cloned());
            }
        }
    }
    m
}

fn run(s: &mut RaftStorage, op: &Op) -> io::Result<()> {
    match op {
        Op::Hard(h) => s.set_hard_state(*h),
        Op::Append(es) => s.append(es),
        Op::Truncate(i) => s.truncate_from(*i),
        Op::AppendAfter(p, es) => s.append_after(*p, es),
    }
}

fn read_model(s: &RaftStorage) -> Model {
    Model {
        hard: s.hard_state(),
        log: all(s),
    }
}

// What recovery may show after dying during `op`: the state before, the
// state after, or for a truncation any prefix in between.
fn allowed(pre: &Model, post: &Model, op: &Op, got: &Model) -> bool {
    if got == pre || got == post {
        return true;
    }
    let cut = match op {
        Op::Truncate(_) | Op::AppendAfter(..) => pre
            .log
            .iter()
            .zip(&post.log)
            .take_while(|(a, b)| a == b)
            .count(),
        _ => return false,
    };
    got.hard == pre.hard
        && got.log.len() >= cut
        && got.log.len() <= pre.log.len()
        && got.log[..] == pre.log[..got.log.len()]
}

const STEPS: usize = 40;

fn workload(seed: u64) -> Vec<Op> {
    let mut r = seed;
    let mut model = Model::default();
    (0..STEPS)
        .map(|_| {
            let op = next_op(&model, &mut r);
            model = apply(&model, &op);
            op
        })
        .collect()
}

fn ticks_for(seed: u64, ops: &[Op]) -> u64 {
    let m = mem(seed);
    let dying = Dying::new(&m, u64::MAX);
    let env: EnvRef = Arc::new(DyingEnv(dying.clone()));
    let mut s = RaftStorage::open(&env, dir(), ID).unwrap();
    s.set_segment_bytes(160);
    for op in ops {
        run(&mut s, op).unwrap();
    }
    dying.ticks.load(std::sync::atomic::Ordering::SeqCst)
}

#[test]
fn qa_a_crash_at_every_write_and_fsync_loses_nothing_acknowledged() {
    for seed in [21, 22, 23] {
        let ops = workload(seed);
        let total = ticks_for(seed, &ops);
        for budget in 0..=total {
            let m = mem(seed);
            let dying = Dying::new(&m, budget);
            let env: EnvRef = Arc::new(DyingEnv(dying.clone()));
            let mut acked = Model::default();
            let mut died = None;
            match RaftStorage::open(&env, dir(), ID) {
                Err(_) => died = Some(None),
                Ok(mut s) => {
                    s.set_segment_bytes(160);
                    for op in &ops {
                        if run(&mut s, op).is_err() {
                            died = Some(Some(op.clone()));
                            break;
                        }
                        acked = apply(&acked, op);
                    }
                }
            }
            let ctx = format!("seed {seed}, budget {budget}/{total}");
            let mut s =
                RaftStorage::open(&eref(&m), dir(), ID).unwrap_or_else(|e| panic!("{ctx}: {e}"));
            let got = read_model(&s);
            match died {
                Some(Some(op)) => {
                    let post = apply(&acked, &op);
                    assert!(
                        allowed(&acked, &post, &op, &got),
                        "{ctx}: {op:?}\n{got:?}\nvs {acked:?}"
                    );
                }
                _ => assert_eq!(got, acked, "{ctx}"),
            }
            // a recovered node keeps going
            let t = got.hard.term + 1;
            s.set_hard_state(hs(t, None)).unwrap();
            s.append(&[e(t, s.last_index() + 1, "after")]).unwrap();
        }
    }
}

#[test]
fn qa_random_operations_and_crashes_match_a_model() {
    for seed in 0..60u64 {
        let m = mem(seed);
        let mut r = seed ^ 0xABCD;
        let mut model = Model::default();
        let mut s = open(&m);
        s.set_segment_bytes(100 + rng(&mut r) % 400);
        for step in 0..120 {
            if rng(&mut r).is_multiple_of(12) {
                drop(s);
                m.crash();
                s = open(&m);
                s.set_segment_bytes(100 + rng(&mut r) % 400);
                assert_eq!(read_model(&s), model, "seed {seed} step {step}");
            }
            let op = next_op(&model, &mut r);
            run(&mut s, &op).unwrap_or_else(|e| panic!("seed {seed} step {step} {op:?}: {e}"));
            model = apply(&model, &op);
        }
        drop(s);
        m.crash();
        assert_eq!(read_model(&open(&m)), model, "seed {seed} end");
    }
}

#[test]
fn qa_random_damage_never_panics() {
    // the fuzz target's loop (fuzz/fuzz_targets/open_raft_damaged.rs) with
    // seeded scripts, so every `cargo test` covers it without cargo-fuzz
    let src = mem(30);
    let mut s = open(&src);
    s.set_hard_state(hs(3, Some(2))).unwrap();
    s.append(&[e(1, 1, "a"), e(1, 2, "bb"), e(2, 3, "ccc")])
        .unwrap();
    s.append(&[e(2, 4, "dddd")]).unwrap();
    s.append(&[e(3, 5, "e"), e(3, 6, "ff"), e(3, 7, "")])
        .unwrap();
    s.truncate_from(6).unwrap();
    s.append(&[e(3, 6, "new")]).unwrap();
    drop(s);
    let image = src.image();
    let mut r = 0xDA_u64;
    for round in 0..3000 {
        let m = mem(31);
        m.create_dir_all(dir()).unwrap();
        let target = (rng(&mut r) as usize) % image.len();
        for (n, (path, bytes)) in image.iter().enumerate() {
            let mut b = bytes.clone();
            if n == target {
                for _ in 0..1 + rng(&mut r) % 4 {
                    let x = rng(&mut r);
                    let len = b.len().max(1);
                    let i = (x >> 8) as usize % len;
                    match x % 4 {
                        0 if !b.is_empty() => b[i] = (x >> 40) as u8,
                        1 => b.truncate(i),
                        2 => b.insert(i.min(b.len()), (x >> 40) as u8),
                        _ if !b.is_empty() => b[i] ^= 1 << ((x >> 40) % 8),
                        _ => {}
                    }
                }
            }
            m.write_all(path, &b).unwrap();
        }
        let Ok(mut s) = RaftStorage::open(&eref(&m), dir(), ID) else {
            continue;
        };
        let got = all(&s);
        // whatever survived is a prefix of what was written
        let want = [
            e(1, 1, "a"),
            e(1, 2, "bb"),
            e(2, 3, "ccc"),
            e(2, 4, "dddd"),
            e(3, 5, "e"),
            e(3, 6, "new"),
        ];
        assert!(
            got.len() <= want.len() && got[..] == want[..got.len()],
            "round {round}: damage produced entries that were never written: {got:?}"
        );
        let t = s.hard_state().term + 1;
        s.set_hard_state(hs(t, None)).unwrap();
        s.append(&[e(t, s.last_index() + 1, "after")]).unwrap();
        drop(s);
        RaftStorage::open(&eref(&m), dir(), ID).unwrap();
    }
}

#[test]
fn sec_an_aliased_segment_name_is_ignored() {
    for seed in 0..16 {
        let m = mem(40 + seed);
        let mut s = open(&m);
        s.set_hard_state(hs(1, None)).unwrap();
        s.append(&[e(1, 1, "acked")]).unwrap();
        drop(s);
        for alias in ["log-1.seg", "log-01.seg", "log-+1.seg"] {
            m.create_truncate(&dir().join(alias)).unwrap();
        }
        let mut s = open(&m);
        assert_eq!(all(&s), vec![e(1, 1, "acked")], "seed {seed}");
        s.append(&[e(1, 2, "next")]).unwrap();
        drop(s);
        assert_eq!(all(&open(&m)).len(), 2, "seed {seed}");
    }
}

#[test]
fn sec_a_bad_override_segment_changes_nothing_before_failing() {
    let m = mem(60);
    let mut s = open(&m);
    s.set_hard_state(hs(1, None)).unwrap();
    s.append(&[e(1, 1, "a"), e(1, 2, "b"), e(1, 3, "c")])
        .unwrap();
    drop(s);
    let before = m.image();
    // a segment 2 claiming to override from index 1, with a term past the
    // stored one, and a valid checksum
    let salt = 7;
    let mut head = record::header(LOG_MAGIC, salt).to_vec();
    let mut ids = Vec::new();
    ids.extend(2u64.to_le_bytes());
    ids.extend(1u64.to_le_bytes());
    head.extend(&ids);
    head.extend(record::salted_crc(salt, &ids).to_le_bytes());
    head.extend(encode_frame(salt, &[e(99, 1, "evil")]));
    let evil = dir().join(format!("log-{:020}.seg", 2));
    m.write_all(&evil, &head).unwrap();
    assert!(RaftStorage::open(&eref(&m), dir(), ID).is_err());
    m.remove_file(&evil).unwrap();
    let mut after = m.image();
    after.remove(&evil);
    assert_eq!(after, before, "the refused open changed files on disk");
    assert_eq!(all(&open(&m)).len(), 3);
}

#[test]
fn sec_a_torn_frame_of_hostile_data_recovers_in_linear_time() {
    // data full of plausible frame lengths used to make the torn-tail scan
    // CRC megabytes at every offset
    let m = mem(61);
    let mut s = open(&m);
    s.set_hard_state(hs(1, None)).unwrap();
    s.append(&[e(1, 1, "kept")]).unwrap();
    let evil: Vec<u8> = (64u32 << 10).to_le_bytes().repeat(256 << 10);
    s.append(&[Entry {
        term: 1,
        index: 2,
        data: evil,
    }])
    .unwrap();
    drop(s);
    let p = seg_path(&m);
    poke(&m, &p, SEG_HEADER + 40, b'!'); // tear the second frame
    let len = m.open_read(&p).unwrap().len().unwrap();
    poke(&m, &p, len - 100, b'!');
    let start = std::time::Instant::now();
    let r = RaftStorage::open(&eref(&m), dir(), ID);
    assert!(
        // about 3s in a debug build; the quadratic scan took minutes. The
        // room between is for a busy machine.
        start.elapsed() < std::time::Duration::from_secs(30),
        "{:?}",
        start.elapsed()
    );
    drop(r);
}

#[test]
fn sec_the_last_segment_number_doesnt_wrap() {
    let m = mem(62);
    let salt = 9;
    let seq = u64::MAX;
    let mut f = record::header(LOG_MAGIC, salt).to_vec();
    let mut ids = Vec::new();
    ids.extend(seq.to_le_bytes());
    ids.extend(1u64.to_le_bytes());
    f.extend(&ids);
    f.extend(record::salted_crc(salt, &ids).to_le_bytes());
    f.extend(encode_frame(salt, &[e(1, 1, "a"), e(1, 2, "b")]));
    m.create_dir_all(dir()).unwrap();
    m.write_all(&dir().join("state"), &encode_state(ID, hs(1, None), (0, 0)))
        .unwrap();
    m.write_all(&dir().join(format!("log-{seq:020}.seg")), &f)
        .unwrap();
    let mut s = open(&m);
    assert_eq!(s.last_index(), 2);
    // a mid-frame cut needs a new segment: refused, not wrapped to 0
    assert!(s.truncate_from(2).is_err());
}

#[test]
fn a_second_open_of_the_same_directory_is_refused() {
    let m = mem(70);
    let s = open(&m);
    let err = RaftStorage::open(&eref(&m), dir(), ID).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err}");
    drop(s);
    open(&m);
}

// ---- a process killed before its fsync, then a power loss ----

#[test]
fn a_vote_recovered_from_the_page_cache_survives_a_power_loss() {
    let m = mem(80);
    let mut s = open(&m);
    s.set_hard_state(hs(5, None)).unwrap();
    drop(s);
    // voting for 1 in term 6, killed between the rename and the directory
    // sync: the OS has the new state, the disk doesn't
    let tmp = dir().join("state.tmp");
    let mut f = m.create_truncate(&tmp).unwrap();
    f.write_all(&encode_state(ID, hs(6, Some(1)), (0, 0)))
        .unwrap();
    f.sync_all().unwrap();
    drop(f);
    m.rename(&tmp, &dir().join("state")).unwrap();

    let mut s = open(&m);
    assert_eq!(s.hard_state(), hs(6, Some(1)));
    s.set_hard_state(hs(6, Some(1))).unwrap(); // candidate 1 asks again
    drop(s);
    m.crash();
    let mut s = open(&m);
    assert_eq!(s.hard_state(), hs(6, Some(1)));
    assert!(s.set_hard_state(hs(6, Some(2))).is_err(), "voted twice");
}

#[test]
fn a_frame_recovered_from_the_page_cache_survives_a_power_loss() {
    let m = mem(81);
    let mut s = open(&m);
    s.set_hard_state(hs(1, None)).unwrap();
    s.append(&[e(1, 1, "a")]).unwrap();
    let p = seg_path(&m);
    let one = m.read_all(&p).unwrap();
    s.append(&[e(1, 2, "b")]).unwrap();
    let two = m.read_all(&p).unwrap();
    drop(s);
    // the second append, killed before its fsync
    m.write_all(&p, &one).unwrap();
    m.open_append(&p)
        .unwrap()
        .write_all(&two[one.len()..])
        .unwrap();

    let mut s = open(&m);
    // the leader sends it again: already there, so it's acknowledged
    s.append_after(1, &[e(1, 2, "b")]).unwrap();
    drop(s);
    m.crash();
    assert_eq!(all(&open(&m)), vec![e(1, 1, "a"), e(1, 2, "b")]);
}

#[test]
fn a_cut_recovered_from_the_page_cache_survives_a_power_loss() {
    let m = mem(82);
    let mut s = open(&m);
    s.set_hard_state(hs(1, None)).unwrap();
    s.append(&[e(1, 1, "a")]).unwrap();
    let p = seg_path(&m);
    let one = m.read_all(&p).unwrap().len() as u64;
    s.append(&[e(1, 2, "b")]).unwrap();
    drop(s);
    // truncate_from(2), killed before its fsync
    m.open_rw(&p).unwrap().set_len(one).unwrap();

    let s = open(&m);
    assert_eq!(s.last_index(), 1);
    drop(s);
    m.crash();
    assert_eq!(all(&open(&m)), vec![e(1, 1, "a")]);
}

#[test]
fn a_directory_belongs_to_one_node() {
    let m = mem(83);
    let mut s = open(&m);
    s.set_hard_state(hs(3, Some(2))).unwrap();
    drop(s);
    let before = m.image();
    let err = RaftStorage::open(&eref(&m), dir(), 2).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("belongs to node 1"), "{err}");
    assert_eq!(m.image(), before);
    assert_eq!(open(&m).hard_state(), hs(3, Some(2)));
}

#[test]
fn a_crash_while_finishing_a_truncation_keeps_the_entries_it_copied() {
    // truncate_from(3) cuts a frame in half: entries 1 and 2 are copied to
    // segment 2, then segment 1 goes. Killed before the copy's fsync, the
    // next open sees the copy in the OS cache and finishes the job. It must
    // not remove the original while the copy can still be lost.
    let first = [e(1, 1, "a"), e(1, 2, "b"), e(1, 3, "c")];
    let (seg1, seg2) = {
        let m = mem(84);
        let mut s = open(&m);
        s.set_hard_state(hs(1, None)).unwrap();
        s.append(&first).unwrap();
        let seg1 = m.read_all(&seg_path(&m)).unwrap();
        s.truncate_from(3).unwrap();
        (seg1, m.read_all(&seg_path(&m)).unwrap())
    };
    let name = |seq: u64| dir().join(format!("log-{seq:020}.seg"));
    let mut finished = false;
    for budget in 0.. {
        let m = mem(85);
        let mut s = open(&m);
        s.set_hard_state(hs(1, None)).unwrap();
        drop(s);
        m.write_all(&name(1), &seg1).unwrap();
        let head = SEG_HEADER as usize;
        m.write_all(&name(2), &seg2[..head]).unwrap();
        m.open_append(&name(2))
            .unwrap()
            .write_all(&seg2[head..])
            .unwrap();

        let dying = Dying::new(&m, budget);
        let env: EnvRef = Arc::new(DyingEnv(dying.clone()));
        finished = RaftStorage::open(&env, dir(), ID).is_ok();
        m.crash();
        let got = all(&open(&m));
        assert!(
            got == first || got == first[..2],
            "budget {budget}: {got:?}"
        );
        if finished {
            break;
        }
    }
    assert!(finished);
}

mod kills;
