//! Adversarial QA tests for #23 (raft persistent state and log storage).
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use super::*;
use crate::env::dying::{Dying, DyingEnv};
use crate::env::{Env, MemEnv};
use std::sync::atomic::Ordering;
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

fn try_open(m: &Arc<MemEnv>) -> io::Result<RaftStorage> {
    RaftStorage::open(&eref(m), dir(), ID)
}

fn rng(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn seg_files(m: &Arc<MemEnv>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = m
        .read_dir(dir())
        .unwrap()
        .into_iter()
        .filter(|p| p.extension().is_some_and(|x| x == "seg"))
        .collect();
    v.sort();
    v
}

fn seg_name(seq: u64) -> PathBuf {
    dir().join(format!("log-{seq:020}.seg"))
}

/// A hand-built segment: header for (seq, first) and one frame per slice.
fn make_seg(salt: u32, seq: u64, first: Index, frames: &[Vec<Entry>]) -> Vec<u8> {
    let mut b = record::header(LOG_MAGIC, salt).to_vec();
    let mut ids = Vec::new();
    ids.extend(seq.to_le_bytes());
    ids.extend(first.to_le_bytes());
    b.extend(&ids);
    b.extend(record::salted_crc(salt, &ids).to_le_bytes());
    assert_eq!(b.len() as u64, SEG_HEADER);
    for f in frames {
        b.extend(encode_frame(salt, f));
    }
    b
}

/// A state file with arbitrary fields and a correct CRC.
fn state_bytes(term: u64, flag: u8, vote: u64, base: (u64, u64)) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(STATE_MAGIC);
    b.extend(STATE_VERSION.to_le_bytes());
    b.extend(term.to_le_bytes());
    b.push(flag);
    b.extend(vote.to_le_bytes());
    b.extend(base.0.to_le_bytes());
    b.extend(base.1.to_le_bytes());
    b.extend(ID.to_le_bytes());
    let crc = crc32(&b);
    b.extend(crc.to_le_bytes());
    b
}

fn plant_state(m: &Arc<MemEnv>, term: u64) {
    m.create_dir_all(dir()).unwrap();
    m.write_all(&dir().join("state"), &state_bytes(term, 0, 0, (0, 0)))
        .unwrap();
}

// damage must be an InvalidData error (typed Corruption is checked separately)
fn is_corrupt(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::InvalidData
}

fn dying_env(m: &Arc<MemEnv>) -> (Arc<Dying>, EnvRef) {
    let d = Dying::new(m, u64::MAX);
    let env: EnvRef = Arc::new(DyingEnv(d.clone()));
    (d, env)
}

fn arm(d: &Arc<Dying>, budget: u64) {
    *d.budget.lock().unwrap() = budget;
    d.ticks.store(0, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// Crash at every tick of a truncation that spans several segments, including
// mid-frame cuts, then crash again at every tick of the recovery itself.
// ---------------------------------------------------------------------------

/// 3- and 2-entry frames, small segments: roughly two frames per segment.
fn build_multi_segment(s: &mut RaftStorage) {
    s.set_segment_bytes(200);
    s.set_hard_state(hs(4, Some(1))).unwrap();
    let mut idx = 1;
    for f in 0..9u64 {
        let term = 1 + f / 3;
        let n = if f % 2 == 0 { 3 } else { 2 };
        let es: Vec<Entry> = (0..n)
            .map(|k| e(term, idx + k, &format!("f{f}-e{k}-xxxxxx")))
            .collect();
        s.append(&es).unwrap();
        idx += n;
    }
}

// After dying somewhere inside `truncate_from(i)` then `append(new)`.
fn check_truncate_outcome(
    ctx: &str,
    pre: &[Entry],
    i: Index,
    new: &Entry,
    truncate_acked: bool,
    append_acked: bool,
    got: &[Entry],
) {
    let keep = (i - 1) as usize;
    let mut post = pre[..keep].to_vec();
    post.push(new.clone());
    assert!(
        got.len() >= keep && got[..keep] == pre[..keep],
        "{ctx}: an entry before the truncation point was lost or changed: {got:?}"
    );
    if append_acked {
        assert_eq!(got, &post[..], "{ctx}: acked append missing");
        return;
    }
    if got == &post[..] {
        return; // the append reached disk but wasn't acked: fine
    }
    if truncate_acked {
        assert_eq!(
            got.len(),
            keep,
            "{ctx}: truncated entries came back: {got:?}"
        );
    } else {
        assert!(
            got.len() <= pre.len() && got[..] == pre[..got.len()],
            "{ctx}: not a prefix of the old log: {got:?}"
        );
    }
}

#[test]
fn qa_crash_at_every_tick_of_a_multi_segment_truncation_and_its_recovery() {
    // the reference log and how many segments it spans
    let m0 = mem(100);
    let mut s0 = open(&m0);
    build_multi_segment(&mut s0);
    let pre = all(&s0);
    let segs = s0.segment_count();
    assert!(segs >= 4, "want several segments, got {segs}");
    drop(s0);
    let last = pre.len() as u64;
    let mut cases = 0;
    for i in 1..=last {
        let new = e(4, i, "NEW");
        // ticks the whole op takes with no crash
        let total = {
            let m = mem(100);
            let (d, env) = dying_env(&m);
            let mut s = RaftStorage::open(&env, dir(), ID).unwrap();
            build_multi_segment(&mut s);
            arm(&d, u64::MAX);
            s.truncate_from(i).unwrap();
            s.append(std::slice::from_ref(&new)).unwrap();
            d.ticks.load(Ordering::SeqCst)
        };
        for budget in 0..=total {
            let m = mem(100);
            let (d, env) = dying_env(&m);
            let mut s = RaftStorage::open(&env, dir(), ID).unwrap();
            build_multi_segment(&mut s);
            arm(&d, budget);
            let t_ok = s.truncate_from(i).is_ok();
            let a_ok = t_ok && s.append(std::slice::from_ref(&new)).is_ok();
            drop(s);
            m.crash();
            let image = m.image();
            let ctx = format!("truncate_from({i}) budget {budget}/{total}");
            let got = all(&try_open(&m).unwrap_or_else(|e| panic!("{ctx}: reopen: {e}")));
            check_truncate_outcome(&ctx, &pre, i, &new, t_ok, a_ok, &got);
            cases += 1;

            // now crash at every tick of the recovery of that same image
            let rec_total = {
                let m2 = mem(101);
                for (p, b) in &image {
                    if p.parent() == Some(dir()) {
                        m2.create_dir_all(dir()).unwrap();
                    }
                    m2.write_all(p, b).unwrap();
                }
                let (d2, env2) = dying_env(&m2);
                drop(RaftStorage::open(&env2, dir(), ID).unwrap());
                d2.ticks.load(Ordering::SeqCst)
            };
            for rb in 0..rec_total {
                let m2 = mem(101);
                m2.create_dir_all(dir()).unwrap();
                for (p, b) in &image {
                    m2.write_all(p, b).unwrap();
                }
                let (d2, env2) = dying_env(&m2);
                arm(&d2, rb);
                let _ = RaftStorage::open(&env2, dir(), ID);
                m2.crash();
                let rctx = format!("{ctx}, recovery crashed at tick {rb}/{rec_total}");
                let mut s2 = try_open(&m2).unwrap_or_else(|e| panic!("{rctx}: second reopen: {e}"));
                let got2 = all(&s2);
                check_truncate_outcome(&rctx, &pre, i, &new, t_ok, a_ok, &got2);
                // and it keeps working
                s2.set_segment_bytes(200);
                let n = s2.last_index() + 1;
                s2.append(&[e(4, n, "after")])
                    .unwrap_or_else(|e| panic!("{rctx}: append after recovery: {e}"));
                drop(s2);
                m2.crash();
                assert_eq!(all(&open(&m2)).len() as u64, n, "{rctx}");
                cases += 1;
            }
        }
    }
    assert!(cases > 100, "only {cases} cases ran");
}

// ---------------------------------------------------------------------------
// Repeated truncate -> crash -> reopen -> append cycles on one directory.
// ---------------------------------------------------------------------------

#[test]
fn qa_repeated_truncate_crash_reopen_append_cycles() {
    for seed in 0..6u64 {
        let m = mem(200 + seed);
        let mut r = seed * 7919 + 1;
        let mut model: Vec<Entry> = Vec::new();
        {
            let mut s = open(&m);
            s.set_hard_state(hs(1, None)).unwrap();
        }
        let mut term = 1;
        for cycle in 0..150 {
            let ctx = format!("seed {seed} cycle {cycle}");
            let (d, env) = dying_env(&m);
            let mut s = RaftStorage::open(&env, dir(), ID).unwrap_or_else(|e| panic!("{ctx}: {e}"));
            assert_eq!(
                all(&s),
                model,
                "{ctx}: recovered log differs from the model"
            );
            // segment bookkeeping must match the directory: no leaked files
            assert_eq!(
                s.segment_count(),
                seg_files(&m).len(),
                "{ctx}: segments on disk vs in memory"
            );
            s.set_segment_bytes(60 + rng(&mut r) % 200);
            if rng(&mut r).is_multiple_of(4) {
                term += 1;
                s.set_hard_state(hs(term, None)).unwrap();
            }
            // grow the log with multi-entry frames
            for _ in 0..1 + rng(&mut r) % 3 {
                let n = 1 + rng(&mut r) % 4;
                let at = s.last_index() + 1;
                let es: Vec<Entry> = (0..n)
                    .map(|k| e(term, at + k, &format!("c{cycle}-{k}")))
                    .collect();
                s.append(&es).unwrap();
                model.extend(es);
            }
            // a truncation (often mid-frame) and an append, dying at a random tick
            let i = 1 + rng(&mut r) % model.len() as u64;
            let new: Vec<Entry> = (0..1 + rng(&mut r) % 3)
                .map(|k| e(term, i + k, &format!("t{cycle}-{k}")))
                .collect();
            let pre = model.clone();
            arm(&d, rng(&mut r) % 14);
            let t_ok = s.truncate_from(i).is_ok();
            let a_ok = t_ok && s.append(&new).is_ok();
            drop(s);
            m.crash();
            let s = try_open(&m).unwrap_or_else(|e| panic!("{ctx}: reopen: {e}"));
            let got = all(&s);
            let keep = (i - 1) as usize;
            let mut post = pre[..keep].to_vec();
            post.extend(new.iter().cloned());
            let ok = if a_ok {
                got == post
            } else if got == post {
                true
            } else if t_ok {
                got == pre[..keep]
            } else {
                got.len() >= keep && got.len() <= pre.len() && got[..] == pre[..got.len()]
            };
            assert!(
                ok,
                "{ctx}: truncate_from({i}) t_ok={t_ok} a_ok={a_ok}: {got:?}"
            );
            model = got;
        }
    }
}

// ---------------------------------------------------------------------------
// append_after: late, duplicate and conflicting messages.
// ---------------------------------------------------------------------------

fn log_1_to_6(m: &Arc<MemEnv>) -> RaftStorage {
    let mut s = open(m);
    s.set_hard_state(hs(3, None)).unwrap();
    // frames [1,2,3] [4,5] [6], terms 1 1 2 | 2 3 | 3
    s.append(&[e(1, 1, "a"), e(1, 2, "b"), e(2, 3, "c")])
        .unwrap();
    s.append(&[e(2, 4, "d"), e(3, 5, "e")]).unwrap();
    s.append(&[e(3, 6, "f")]).unwrap();
    s
}

#[test]
fn qa_append_after_late_or_duplicate_messages_write_nothing_and_cut_nothing() {
    let m = mem(300);
    drop(log_1_to_6(&m));
    let (d, env) = dying_env(&m);
    let mut s = RaftStorage::open(&env, dir(), ID).unwrap();
    let before = all(&s);
    arm(&d, u64::MAX);
    // every subrange of the log, re-sent late, is a no-op
    for prev in 0..6u64 {
        for hi in prev + 1..=6 {
            let es = before[prev as usize..hi as usize].to_vec();
            s.append_after(prev, &es).unwrap();
            assert_eq!(all(&s), before, "append_after({prev}, ..{hi})");
        }
        s.append_after(prev, &[]).unwrap();
    }
    assert_eq!(
        d.ticks.load(Ordering::SeqCst),
        0,
        "a duplicate message must not write or fsync anything"
    );
    // a late message that extends: matching prefix kept, tail appended
    s.append_after(4, &[e(3, 5, "e"), e(3, 6, "f"), e(3, 7, "g")])
        .unwrap();
    assert_eq!(s.last_index(), 7);
    assert_eq!(all(&s)[..6], before[..]);
    // a conflict after a matching prefix cuts only from the conflict
    s.append_after(2, &[e(2, 3, "c"), e(2, 4, "d"), e(2, 5, "X")])
        .unwrap();
    let got = all(&s);
    assert_eq!(got[..4], before[..4]);
    assert_eq!(got.len(), 5, "6 and 7 follow the conflict and must go");
    assert_eq!(got[4].data, b"X");
    drop(s);
    m.crash();
    assert_eq!(all(&open(&m)), got);
}

#[test]
fn qa_append_after_refused_entries_must_not_truncate_first_term_too_high() {
    // input:    log 1..6 (last term 3, stored term 3),
    //           append_after(3, [4@term 5]) -- term 5 was never persisted
    // expected: InvalidInput and the log untouched, like append() promises
    let m = mem(301);
    let mut s = log_1_to_6(&m);
    let before = all(&s);
    let r = s.append_after(3, &[e(5, 4, "future")]);
    assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        all(&s),
        before,
        "a refused append_after destroyed entries 4..6 before refusing"
    );
}

#[test]
fn qa_append_after_refused_entries_must_not_truncate_falling_term() {
    // input:    log 1..6, append_after(4, [5@term 1]) -- term below entry 4's 2
    // expected: InvalidInput, log untouched
    let m = mem(302);
    let mut s = log_1_to_6(&m);
    let before = all(&s);
    let r = s.append_after(4, &[e(1, 5, "old")]);
    assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        all(&s),
        before,
        "entries 5..6 were truncated by a refused call"
    );
    drop(s);
    m.crash();
    assert_eq!(all(&open(&m)), before, "and the loss is durable");
}

#[test]
fn qa_append_after_refused_oversize_must_not_truncate_or_poison() {
    // input:    log 1..6, append_after(4, [5@term 2 with MAX_FRAME_BODY bytes])
    //           (entry 5 has term 3, so 5 conflicts)
    // expected: InvalidInput, log untouched, storage still writable
    let m = mem(303);
    let mut s = log_1_to_6(&m);
    let before = all(&s);
    let big = Entry {
        term: 2,
        index: 5,
        data: vec![7u8; MAX_FRAME_BODY],
    };
    let r = s.append_after(4, &[big]);
    assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert_eq!(all(&s), before, "a refused append_after truncated 5..6");
    s.append(&[e(3, 7, "still writable")])
        .expect("an InvalidInput refusal must not poison the storage");
}

// ---------------------------------------------------------------------------
// MAX_FRAME_BODY
// ---------------------------------------------------------------------------

#[test]
fn qa_an_append_of_exactly_max_frame_body_round_trips() {
    let m = mem(400);
    let mut s = open(&m);
    s.set_hard_state(hs(1, None)).unwrap();
    // body = count(4) + ENTRY_HEAD + data
    let data = vec![0xABu8; MAX_FRAME_BODY - 4 - ENTRY_HEAD];
    s.append(&[Entry {
        term: 1,
        index: 1,
        data: data.clone(),
    }])
    .unwrap();
    drop(s);
    m.crash();
    let s = open(&m);
    assert_eq!(s.entries(1, 2, 0).unwrap()[0].data, data);
}

#[test]
fn qa_an_oversize_append_is_refused_without_poisoning() {
    // input:    append([1@1 with MAX_FRAME_BODY - 4 - ENTRY_HEAD + 1 bytes])
    // expected: InvalidInput, nothing written, the next valid append works
    // (append() documents InvalidInput refusals as "nothing written")
    let m = mem(401);
    let mut s = open(&m);
    s.set_hard_state(hs(1, None)).unwrap();
    let r = s.append(&[Entry {
        term: 1,
        index: 1,
        data: vec![0u8; MAX_FRAME_BODY - 4 - ENTRY_HEAD + 1],
    }]);
    assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert_eq!(s.last_index(), 0);
    s.append(&[e(1, 1, "small")])
        .expect("an oversize refusal poisoned the storage; a restart is needed to write again");
}

#[test]
fn qa_garbage_frame_lengths_are_rejected_without_allocating() {
    for len in [MAX_FRAME_BODY as u32 + 1, u32::MAX, 0, 3] {
        // at the tail of the newest segment: a torn frame, dropped
        let m = mem(402);
        plant_state(&m, 1);
        let mut seg = make_seg(9, 1, 1, &[vec![e(1, 1, "ok")]]);
        seg.extend(len.to_le_bytes());
        seg.extend([0u8; 4]);
        seg.extend([0u8; 64]);
        m.write_all(&seg_name(1), &seg).unwrap();
        let s = try_open(&m).unwrap_or_else(|e| panic!("len {len}: {e}"));
        assert_eq!(all(&s), vec![e(1, 1, "ok")], "len {len}");

        // followed by an intact frame: corruption, never a reset
        let m = mem(403);
        plant_state(&m, 1);
        let mut seg = make_seg(9, 1, 1, &[vec![e(1, 1, "ok")]]);
        seg.extend(len.to_le_bytes());
        seg.extend([0u8; 4]);
        seg.extend(encode_frame(9, &[e(1, 2, "after")]));
        m.write_all(&seg_name(1), &seg).unwrap();
        let err = try_open(&m).unwrap_err();
        assert!(Corruption::of(&err).is_some(), "len {len}: {err}");
    }
}

// ---------------------------------------------------------------------------
// Recovery with an override segment (a mid-frame truncation's copy) that is
// torn, empty or header-only.
// ---------------------------------------------------------------------------

// seq 1: frames [1,2,3] [4,5]; seq 2 overrides from 1 with [1,2] (what
// truncate_from(3) writes before cleaning up)
fn override_case(seq2: &[u8]) -> io::Result<Vec<Entry>> {
    let m = mem(500);
    plant_state(&m, 2);
    let seg1 = make_seg(
        11,
        1,
        1,
        &[
            vec![e(1, 1, "a"), e(1, 2, "b"), e(2, 3, "c")],
            vec![e(2, 4, "d"), e(2, 5, "e")],
        ],
    );
    m.write_all(&seg_name(1), &seg1).unwrap();
    m.write_all(&seg_name(2), seq2).unwrap();
    let mut s = try_open(&m)?;
    let got = all(&s);
    // recovery left a consistent directory: it reopens the same and appends
    let n = s.last_index() + 1;
    s.append(&[e(2, n, "z")]).unwrap();
    drop(s);
    m.crash();
    let again = all(&open(&m));
    assert_eq!(again.len() as u64, n);
    assert_eq!(again[..got.len()], got[..]);
    Ok(got)
}

#[test]
fn qa_an_override_segment_that_is_whole_wins() {
    let full = make_seg(22, 2, 1, &[vec![e(1, 1, "a"), e(1, 2, "b")]]);
    assert_eq!(
        override_case(&full).unwrap(),
        vec![e(1, 1, "a"), e(1, 2, "b")]
    );
    // and one that overrides from a later frame boundary
    let at4 = make_seg(22, 2, 4, &[vec![e(2, 4, "D")]]);
    let got = override_case(&at4).unwrap();
    assert_eq!(got.len(), 4);
    assert_eq!(got[3], e(2, 4, "D"));
}

#[test]
fn qa_a_torn_empty_or_header_only_override_segment_leaves_the_old_log() {
    let old = vec![
        e(1, 1, "a"),
        e(1, 2, "b"),
        e(2, 3, "c"),
        e(2, 4, "d"),
        e(2, 5, "e"),
    ];
    let full = make_seg(22, 2, 1, &[vec![e(1, 1, "a"), e(1, 2, "b")]]);
    let h = SEG_HEADER as usize;
    let variants: Vec<(&str, Vec<u8>)> = vec![
        ("zero bytes", Vec::new()),
        ("half a header", full[..h / 2].to_vec()),
        ("header only", full[..h].to_vec()),
        ("frame head only", full[..h + FRAME_HEAD].to_vec()),
        ("frame cut one byte short", full[..full.len() - 1].to_vec()),
        ("last frame byte flipped", {
            let mut b = full.clone();
            let n = b.len();
            b[n - 1] ^= 0xFF;
            b
        }),
    ];
    for (what, bytes) in variants {
        let got = override_case(&bytes).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(got, old, "{what}");
    }
}

#[test]
fn qa_an_override_segment_pointing_into_the_middle_of_a_frame_is_corruption() {
    // seq 2 claims to start at 2, which is inside frame [1,2,3]
    let bad = make_seg(22, 2, 2, &[vec![e(1, 2, "b")]]);
    let err = override_case(&bad).unwrap_err();
    assert!(is_corrupt(&err), "{err}");
}

// ---------------------------------------------------------------------------
// Segments with gaps, out-of-order seqs, mismatched headers.
// ---------------------------------------------------------------------------

fn seg_case(files: &[(u64, Vec<u8>)]) -> io::Result<Vec<Entry>> {
    let m = mem(600);
    plant_state(&m, 3);
    for (seq, b) in files {
        m.write_all(&seg_name(*seq), b).unwrap();
    }
    try_open(&m).map(|s| all(&s))
}

#[test]
fn qa_segment_sequence_and_index_damage() {
    let s1 = make_seg(1, 1, 1, &[vec![e(1, 1, "a"), e(1, 2, "b")]]);
    // a gap in seq numbers is fine as long as indexes run on
    let s3 = make_seg(3, 3, 3, &[vec![e(1, 3, "c")]]);
    assert_eq!(seg_case(&[(1, s1.clone()), (3, s3)]).unwrap().len(), 3);

    let corrupt = |files: &[(u64, Vec<u8>)], what: &str| {
        let err = seg_case(files).expect_err(what);
        assert!(is_corrupt(&err), "{what}: {err}");
    };
    // an index gap between segments
    corrupt(
        &[
            (1, s1.clone()),
            (2, make_seg(2, 2, 4, &[vec![e(1, 4, "d")]])),
        ],
        "index gap",
    );
    // a first index of 0
    corrupt(&[(1, make_seg(1, 1, 0, &[vec![e(1, 0, "z")]]))], "first 0");
    // the only segment starts past 1
    corrupt(
        &[(1, make_seg(1, 1, 2, &[vec![e(1, 2, "b")]]))],
        "starts at 2",
    );
    // header first index disagrees with its entries
    corrupt(
        &[
            (1, s1.clone()),
            (2, make_seg(2, 2, 3, &[vec![e(1, 4, "d")]])),
        ],
        "header vs entries",
    );
    // a file name that disagrees with the seq in its header, with data
    corrupt(
        &[
            (1, s1.clone()),
            (2, make_seg(2, 5, 3, &[vec![e(1, 3, "c")]])),
        ],
        "name vs header seq",
    );
    // the same, on a non-newest segment
    corrupt(
        &[
            (1, make_seg(1, 9, 1, &[vec![e(1, 1, "a")]])),
            (2, make_seg(2, 2, 2, &[vec![e(1, 2, "b")]])),
        ],
        "non-newest header seq",
    );
    // a torn (short) header on a segment that isn't the newest
    corrupt(
        &[
            (1, s1[..10].to_vec()),
            (2, make_seg(2, 2, 1, &[vec![e(1, 1, "a")]])),
        ],
        "short header not newest",
    );
    // a term above the stored term (3)
    corrupt(
        &[(1, make_seg(1, 1, 1, &[vec![e(4, 1, "a")]]))],
        "term > state",
    );
    // terms going down across segments
    corrupt(
        &[
            (1, make_seg(1, 1, 1, &[vec![e(2, 1, "a")]])),
            (2, make_seg(2, 2, 2, &[vec![e(1, 2, "b")]])),
        ],
        "falling term",
    );
    // a frame with count 0 in the middle
    let mut zero = make_seg(1, 1, 1, &[vec![e(1, 1, "a")]]);
    let body = 0u32.to_le_bytes();
    zero.extend(4u32.to_le_bytes());
    zero.extend(record::salted_crc(1, &body).to_le_bytes());
    zero.extend(body);
    zero.extend(encode_frame(1, &[e(1, 2, "b")]));
    corrupt(&[(1, zero)], "count 0 frame");
    // a segment whose header was written with a different salt than its frames
    let mut mixed = make_seg(1, 1, 1, &[]);
    mixed.extend(encode_frame(2, &[e(1, 1, "a")]));
    mixed.extend(encode_frame(1, &[e(1, 2, "b")]));
    corrupt(&[(1, mixed)], "wrong salt then intact");
}

// ---------------------------------------------------------------------------
// The state file.
// ---------------------------------------------------------------------------

#[test]
fn qa_state_file_damage_is_always_an_error() {
    let good = state_bytes(5, 1, 7, (0, 0));
    let mut cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("one byte short", good[..good.len() - 1].to_vec()),
        ("one byte long", {
            let mut b = good.clone();
            b.push(0);
            b
        }),
        ("double length", [good.clone(), good.clone()].concat()),
        ("vote flag 2", state_bytes(5, 2, 7, (0, 0))),
        ("vote flag 0xFF", state_bytes(5, 0xFF, 7, (0, 0))),
        ("snapshot base set", state_bytes(5, 1, 7, (3, 1))),
        ("bad magic", {
            let mut b = good.clone();
            b[0] = b'X';
            b
        }),
    ];
    let mut newer = good.clone();
    newer[8] = STATE_VERSION as u8 + 1;
    let crc = crc32(&newer[..STATE_LEN - 4]);
    newer[STATE_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
    cases.push(("newer version", newer));
    for (what, bytes) in cases {
        for with_log in [false, true] {
            let m = mem(700);
            m.create_dir_all(dir()).unwrap();
            m.write_all(&dir().join("state"), &bytes).unwrap();
            if with_log {
                m.write_all(&seg_name(1), &make_seg(1, 1, 1, &[vec![e(1, 1, "a")]]))
                    .unwrap();
            }
            let err = try_open(&m).expect_err(what);
            assert!(Corruption::of(&err).is_some(), "{what}: {err}");
            // and the file was left as it was
            assert_eq!(m.read_all(&dir().join("state")).unwrap(), bytes, "{what}");
        }
    }
    // vote flag 0 with a non-zero vote field: treated as no vote, not garbage
    let m = mem(701);
    m.create_dir_all(dir()).unwrap();
    m.write_all(&dir().join("state"), &state_bytes(5, 0, 99, (0, 0)))
        .unwrap();
    assert_eq!(open(&m).hard_state(), hs(5, None));
}

#[test]
fn qa_a_state_tmp_next_to_a_log_without_state_is_refused_and_the_log_kept() {
    let m = mem(800);
    let mut s = open(&m);
    s.set_hard_state(hs(2, Some(3))).unwrap();
    s.append(&[e(2, 1, "a")]).unwrap();
    drop(s);
    let state = m.read_all(&dir().join("state")).unwrap();
    m.remove_file(&dir().join("state")).unwrap();
    m.sync_dir(&dir().join("state")).unwrap(); // the loss is durable
    m.write_all(&dir().join("state.tmp"), &state).unwrap();
    let segs_before: Vec<(PathBuf, Vec<u8>)> = seg_files(&m)
        .into_iter()
        .map(|p| {
            let b = m.read_all(&p).unwrap();
            (p, b)
        })
        .collect();
    let err = try_open(&m).unwrap_err();
    assert!(err.to_string().contains("vote twice"), "{err}");
    for (p, b) in &segs_before {
        assert_eq!(&m.read_all(p).unwrap(), b, "{} changed", p.display());
    }
    assert!(!m.exists(&dir().join("state")), "no state was invented");
    // still refused on every later attempt
    assert!(try_open(&m).is_err());
    m.crash();
    assert!(try_open(&m).is_err());
}

#[test]
fn qa_only_a_state_tmp_is_a_fresh_node() {
    let m = mem(801);
    m.create_dir_all(dir()).unwrap();
    m.write_all(&dir().join("state.tmp"), &state_bytes(9, 1, 1, (0, 0)))
        .unwrap();
    let s = open(&m);
    assert_eq!(s.hard_state(), HardState::default());
    assert!(!m.exists(&dir().join("state.tmp")));
}

#[test]
fn qa_a_crash_at_every_tick_of_first_open_never_bricks_the_node() {
    let total = {
        let m = mem(802);
        let (d, env) = dying_env(&m);
        drop(RaftStorage::open(&env, dir(), ID).unwrap());
        d.ticks.load(Ordering::SeqCst)
    };
    for b in 0..total {
        let m = mem(802);
        let (d, env) = dying_env(&m);
        arm(&d, b);
        assert!(RaftStorage::open(&env, dir(), ID).is_err());
        m.crash();
        let s = try_open(&m).unwrap_or_else(|e| panic!("tick {b}/{total}: {e}"));
        assert_eq!(s.hard_state(), HardState::default());
    }
}

// ---------------------------------------------------------------------------
// entries() bounds.
// ---------------------------------------------------------------------------

#[test]
fn qa_entries_bounds() {
    let m = mem(900);
    let s = open(&m);
    // empty log: nothing is in range
    for (lo, hi) in [(0, 1), (1, 1), (1, 2), (0, 0), (1, u64::MAX)] {
        assert_eq!(
            s.entries(lo, hi, usize::MAX).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "empty [{lo}, {hi})"
        );
    }
    drop(s);
    let mut s = log_1_to_6(&m);
    s.set_segment_bytes(1);
    s.append(&[e(3, 7, "g"), e(3, 8, "h")]).unwrap();
    for (lo, hi) in [
        (0, 1),
        (3, 3),
        (4, 3),
        (1, 10),
        (9, 10),
        (8, u64::MAX),
        (u64::MAX, u64::MAX),
        (u64::MAX - 1, u64::MAX),
    ] {
        assert!(s.entries(lo, hi, usize::MAX).is_err(), "[{lo}, {hi})");
    }
    // across segments, with every max_bytes
    let full = s.entries(1, 9, usize::MAX).unwrap();
    assert_eq!(full.len(), 8);
    for (k, x) in full.iter().enumerate() {
        assert_eq!(x.index, k as u64 + 1);
    }
    for max in 0..200 {
        let got = s.entries(2, 9, max).unwrap();
        assert!(!got.is_empty());
        assert_eq!(got[..], full[1..1 + got.len()]);
        let sum: usize = got.iter().map(|x| 20 + x.data.len()).sum();
        assert!(got.len() == 1 || sum <= max, "max {max}: {sum} bytes");
    }
    // after a truncation, the removed range is out of bounds
    s.truncate_from(5).unwrap();
    assert!(s.entries(5, 6, 100).is_err());
    assert!(s.entries(1, 6, 100).is_err());
    assert_eq!(s.entries(4, 5, 100).unwrap().len(), 1);
    assert_eq!(s.term_at(5), None);
    assert_eq!(s.term_at(u64::MAX), None);
    assert_eq!(s.term_at(0), Some(0));
}

// ---------------------------------------------------------------------------
// Poisoning after a failure at each operation type, at each tick.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Kind {
    Hard,
    Append,
    AppendRoll,
    TruncFrame,
    TruncMid,
    AppendAfterCut,
}

fn do_op(s: &mut RaftStorage, k: Kind) -> io::Result<()> {
    match k {
        Kind::Hard => s.set_hard_state(hs(9, Some(1))),
        Kind::Append => s.append(&[e(3, 7, "g")]),
        Kind::AppendRoll => {
            s.set_segment_bytes(1);
            s.append(&[e(3, 7, "g")])
        }
        Kind::TruncFrame => s.truncate_from(4),
        Kind::TruncMid => s.truncate_from(5),
        Kind::AppendAfterCut => s.append_after(3, &[e(3, 4, "X"), e(3, 5, "Y")]),
    }
}

#[test]
fn qa_a_failure_at_any_tick_of_any_write_poisons_every_later_write() {
    for k in [
        Kind::Hard,
        Kind::Append,
        Kind::AppendRoll,
        Kind::TruncFrame,
        Kind::TruncMid,
        Kind::AppendAfterCut,
    ] {
        let total = {
            let m = mem(1000);
            drop(log_1_to_6(&m));
            let (d, env) = dying_env(&m);
            let mut s = RaftStorage::open(&env, dir(), ID).unwrap();
            arm(&d, u64::MAX);
            do_op(&mut s, k).unwrap();
            d.ticks.load(Ordering::SeqCst)
        };
        assert!(total > 0, "{k:?} wrote nothing");
        for b in 0..total {
            let m = mem(1000);
            drop(log_1_to_6(&m));
            let (d, env) = dying_env(&m);
            let mut s = RaftStorage::open(&env, dir(), ID).unwrap();
            arm(&d, b);
            assert!(do_op(&mut s, k).is_err(), "{k:?} tick {b}");
            // every write is now refused with the poison message, even ones
            // that would be no-ops or InvalidInput
            let n = s.last_index() + 1;
            let attempts: Vec<(&str, io::Result<()>)> = vec![
                ("hard same", s.set_hard_state(s.hard_state())),
                ("hard new", s.set_hard_state(hs(50, None))),
                ("append empty", s.append(&[])),
                ("append", s.append(&[e(3, n, "z")])),
                ("truncate past end", s.truncate_from(u64::MAX)),
                ("truncate", s.truncate_from(1)),
                ("append_after empty", s.append_after(0, &[])),
            ];
            for (what, r) in attempts {
                let err = r.expect_err(what);
                assert!(
                    err.to_string().contains("restart"),
                    "{k:?} tick {b}, {what}: {err}"
                );
            }
            drop(s);
            m.crash();
            // and a restart recovers
            let mut s = try_open(&m).unwrap_or_else(|e| panic!("{k:?} tick {b}: {e}"));
            let t = s.hard_state().term.max(3) + 1;
            s.set_hard_state(hs(t, None)).unwrap();
            let n = s.last_index() + 1;
            s.append(&[e(t, n, "recovered")]).unwrap();
        }
    }
}

#[test]
fn qa_invalid_input_never_poisons() {
    let m = mem(1001);
    let mut s = log_1_to_6(&m);
    let refusals: Vec<(&str, io::Result<()>)> = vec![
        ("term down", s.set_hard_state(hs(1, None))),
        ("gap", s.append(&[e(3, 9, "x")])),
        ("term past state", s.append(&[e(4, 7, "x")])),
        ("truncate 0", s.truncate_from(0)),
        ("append_after past end", s.append_after(7, &[])),
        ("append_after index gap", s.append_after(2, &[e(3, 9, "x")])),
    ];
    for (what, r) in refusals {
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidInput, "{what}");
    }
    s.set_hard_state(hs(3, Some(2))).unwrap();
    s.append(&[e(3, 7, "fine")]).unwrap();
}

#[test]
fn qa_every_recovery_damage_error_carries_a_typed_corruption() {
    // record::Corruption documents "Get it back with Corruption::of"; errors
    // built with with_context() re-wrap the message and drop the type.
    let s1 = make_seg(1, 1, 1, &[vec![e(1, 1, "a"), e(1, 2, "b")]]);
    type Files = Vec<(u64, Vec<u8>)>;
    let cases: Vec<(&str, Files)> = vec![
        (
            "index gap",
            vec![
                (1, s1.clone()),
                (2, make_seg(2, 2, 4, &[vec![e(1, 4, "d")]])),
            ],
        ),
        (
            "entry index vs header",
            vec![
                (1, s1.clone()),
                (2, make_seg(2, 2, 3, &[vec![e(1, 4, "d")]])),
            ],
        ),
        (
            "override mid-frame",
            vec![
                (1, s1.clone()),
                (2, make_seg(2, 2, 2, &[vec![e(1, 2, "b")]])),
            ],
        ),
    ];
    for (what, files) in cases {
        let err = seg_case(&files).expect_err(what);
        assert!(Corruption::of(&err).is_some(), "{what}: untyped: {err}");
    }
    // a missing state next to a log
    let m = mem(1100);
    let mut s = open(&m);
    s.set_hard_state(hs(1, None)).unwrap();
    s.append(&[e(1, 1, "a")]).unwrap();
    drop(s);
    m.remove_file(&dir().join("state")).unwrap();
    let err = try_open(&m).unwrap_err();
    assert!(
        Corruption::of(&err).is_some(),
        "missing state: untyped: {err}"
    );
}
