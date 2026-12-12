//! QA: range and prefix scans that seek each table and skip tables outside
//! the scan, checked against a BTreeMap model on awkward keys.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use youdaheDB::env::{EnvRef, MemEnv};
use youdaheDB::{Engine, Scan};

const DIR: &str = "/db";

fn open(mem: &Arc<MemEnv>) -> Engine {
    let env: EnvRef = mem.clone();
    Engine::open_with_env(&env, DIR).unwrap()
}

fn rows(scan: Scan<'_>) -> Vec<(String, String)> {
    scan.iter()
        .unwrap()
        .collect::<std::io::Result<_>>()
        .unwrap()
}

type Model = BTreeMap<String, String>;

fn model_range(m: &Model, start: Option<&str>, end: Option<&str>) -> Vec<(String, String)> {
    m.iter()
        .filter(|(k, _)| start.is_none_or(|s| k.as_str() >= s))
        .filter(|(k, _)| end.is_none_or(|e| k.as_str() < e))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn model_prefix(m: &Model, p: &str) -> Vec<(String, String)> {
    m.iter()
        .filter(|(k, _)| k.starts_with(p))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

// keys that are prefixes of each other, the empty key, NUL, multibyte UTF-8
// and the highest code point. A key can't start with NUL (that range is
// reserved, #127), so "\u{1}", the first key after it, stands in.
const KEYS: &[&str] = &[
    "",
    "\u{1}",
    "a",
    "a\0",
    "a\0\0",
    "aa",
    "ab",
    "ab\u{7f}",
    "abc",
    "b",
    "ba",
    "m",
    "z",
    "zz",
    "\u{7f}",
    "\u{80}",
    "é",
    "éa",
    "é\0",
    "日",
    "日本",
    "日本語",
    "\u{10FFFF}",
    "\u{10FFFF}\u{10FFFF}",
];

fn probes() -> Vec<Option<String>> {
    let mut p: Vec<Option<String>> = vec![None];
    for k in KEYS {
        p.push(Some(k.to_string()));
        p.push(Some(format!("{k}\0")));
        p.push(Some(format!("{k}a")));
    }
    // a lone lead byte can't occur in a str; these sit between code points
    p.push(Some("\u{FFFF}".into()));
    p.push(Some("k".into()));
    p
}

fn check_all(db: &Engine, m: &Model, ctx: &str) {
    let probes = probes();
    for s in &probes {
        for e in &probes {
            let (s, e) = (s.as_deref(), e.as_deref());
            assert_eq!(
                rows(db.scan_range(s, e).unwrap()),
                model_range(m, s, e),
                "{ctx}: scan_range({s:?}, {e:?})"
            );
        }
        let p = s.as_deref().unwrap_or("");
        assert_eq!(
            rows(db.scan_prefix(p).unwrap()),
            model_prefix(m, p),
            "{ctx}: scan_prefix({p:?})"
        );
    }
    // a prefix longer than every key
    let long = "a".repeat(5000);
    assert_eq!(rows(db.scan_prefix(&long).unwrap()), vec![]);
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

// random puts and deletes over the awkward keys, flushed into many small
// overlapping tables (single-key and tombstone-only ones included), compacted
// now and then, reopened now and then; every scan matches the model
#[test]
fn awkward_keys_across_many_tables_match_a_model() {
    for seed in 1..=6u64 {
        let mem = Arc::new(MemEnv::new(seed));
        let mut db = open(&mem);
        let mut m = Model::new();
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        for round in 0..40 {
            let ops = 1 + rng.below(4);
            for _ in 0..ops {
                let k = KEYS[rng.below(KEYS.len())];
                if rng.below(3) == 0 {
                    db.delete(k).unwrap();
                    m.remove(k);
                } else {
                    let v = format!("{seed}-{round}-{}", rng.below(1000));
                    db.put(k, &v).unwrap();
                    m.insert(k.to_string(), v);
                }
            }
            match rng.below(10) {
                0..=5 => db.flush().unwrap(),
                6 => db.compact().unwrap(),
                7 => {
                    db.flush().unwrap();
                    drop(db);
                    db = open(&mem);
                }
                _ => {} // left in the memtable
            }
            check_all(&db, &m, &format!("seed {seed} round {round}"));
        }
    }
}

// one big table of many blocks; every key as a start, and just past every
// key, lands on the right first row (covers starts equal to a block's first
// key, the table's largest key, and the gap after it)
#[test]
fn every_start_in_a_many_block_table_lands_on_the_right_key() {
    let mem = Arc::new(MemEnv::new(7));
    let db = open(&mem);
    let mut m = Model::new();
    for i in 0..3_000u32 {
        // variable value sizes so block boundaries fall unevenly
        let k = format!("k{i:05}");
        let v = "v".repeat((i as usize * 37) % 200);
        db.put(&k, &v).unwrap();
        m.insert(k, v);
    }
    db.put("", "empty").unwrap();
    m.insert("".into(), "empty".into());
    db.flush().unwrap();
    let db = {
        drop(db);
        open(&mem)
    };
    let keys: Vec<String> = m.keys().cloned().collect();
    for (i, k) in keys.iter().enumerate() {
        let got: Vec<String> = db
            .scan_range(Some(k), None)
            .unwrap()
            .iter()
            .unwrap()
            .take(2)
            .map(|r| r.unwrap().0)
            .collect();
        let want: Vec<String> = keys[i..].iter().take(2).cloned().collect();
        assert_eq!(got, want, "start {k:?}");
        let past = format!("{k}\0");
        let got: Vec<String> = db
            .scan_range(Some(&past), None)
            .unwrap()
            .iter()
            .unwrap()
            .take(1)
            .map(|r| r.unwrap().0)
            .collect();
        let want: Vec<String> = keys[i + 1..].iter().take(1).cloned().collect();
        assert_eq!(got, want, "start just past {k:?}");
    }
    assert_eq!(rows(db.scan_range(Some("k99999"), None).unwrap()), vec![]);
    assert_eq!(rows(db.scan_range(Some(""), Some("")).unwrap()), vec![]);
    assert_eq!(
        rows(db.scan_range(Some("k00002"), Some("k00001")).unwrap()),
        vec![]
    );
    assert_eq!(rows(db.scan_prefix("").unwrap()).len(), 3_001);
    assert_eq!(rows(db.scan_prefix("k0299").unwrap()).len(), 10);
}

// a newer table holding only a tombstone (smallest == largest == the key)
// must not be the one pruned while the older value's table is kept
#[test]
fn a_tombstone_only_table_shadows_an_older_wide_table() {
    let mem = Arc::new(MemEnv::new(8));
    let db = open(&mem);
    for k in ["a", "m", "m\0", "mm", "z"] {
        db.put(k, "old").unwrap();
    }
    db.flush().unwrap();
    db.delete("m").unwrap();
    db.flush().unwrap();
    db.delete("").unwrap(); // tombstone for a key never written
    db.flush().unwrap();
    db.put("mm", "new").unwrap();
    db.flush().unwrap();
    for _ in 0..2 {
        let want = |ks: &[(&str, &str)]| -> Vec<(String, String)> {
            ks.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert_eq!(rows(db.scan_range(Some("m"), Some("m\0")).unwrap()), vec![]);
        assert_eq!(
            rows(db.scan_range(Some("m"), Some("n")).unwrap()),
            want(&[("m\0", "old"), ("mm", "new")])
        );
        assert_eq!(
            rows(db.scan_prefix("m").unwrap()),
            want(&[("m\0", "old"), ("mm", "new")])
        );
        assert_eq!(rows(db.scan_prefix("mm").unwrap()), want(&[("mm", "new")]));
        assert_eq!(
            rows(db.scan_range(None, Some("b")).unwrap()),
            want(&[("a", "old")])
        );
        db.compact().unwrap();
    }
}

// writers flush while readers scan, so scans meet a frozen memtable; every
// key acked before a scan started must be in it
#[test]
fn scans_racing_flushes_never_lose_an_acked_key() {
    let mem = Arc::new(MemEnv::new(9));
    let db = Arc::new(open(&mem));
    let acked = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let (db, acked, done) = (db.clone(), acked.clone(), done.clone());
        thread::spawn(move || {
            for i in 0..3_000usize {
                db.put(&format!("p{i:05}"), &"x".repeat(100)).unwrap();
                acked.store(i + 1, Ordering::SeqCst);
                if i % 97 == 0 {
                    db.flush().unwrap();
                }
                if i % 1001 == 0 {
                    db.compact().unwrap();
                }
            }
            done.store(true, Ordering::SeqCst);
        })
    };
    let readers: Vec<_> = (0..3)
        .map(|r| {
            let (db, acked, done) = (db.clone(), acked.clone(), done.clone());
            thread::spawn(move || {
                let mut n = 0u64;
                while !done.load(Ordering::SeqCst) {
                    let before = acked.load(Ordering::SeqCst);
                    let (got, want): (Vec<String>, Vec<String>) = if r == 0 {
                        let got = rows(db.scan_prefix("p").unwrap());
                        (
                            got.into_iter().map(|e| e.0).take(before).collect(),
                            (0..before).map(|i| format!("p{i:05}")).collect(),
                        )
                    } else {
                        // a page starting in the middle of what is acked
                        let from = before / 2;
                        let s = format!("p{from:05}");
                        let got = rows(
                            db.scan_range(Some(&s), Some(&format!("p{before:05}")))
                                .unwrap(),
                        );
                        (
                            got.into_iter().map(|e| e.0).collect(),
                            (from..before).map(|i| format!("p{i:05}")).collect(),
                        )
                    };
                    assert_eq!(got, want, "reader {r} scan {n} acked {before}");
                    n += 1;
                }
            })
        })
        .collect();
    writer.join().unwrap();
    for r in readers {
        r.join().unwrap();
    }
}
