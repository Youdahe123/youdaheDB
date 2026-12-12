#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! QA for #5: bloom filters per SSTable. Every check goes through the public
//! Engine API: each key is written exactly once into one table, so a filter
//! false negative shows up as `get` returning None.

use std::path::PathBuf;
use std::process::Command;
use youdaheDB::Engine;

fn fresh_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bloom_qa_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn value_for(key: &str) -> String {
    format!("v:{}:{}", key.len(), key)
}

const CHILD_ENV: &str = "YOUDAHEDB_BLOOM_QA_CHILD_DIR";
const CHILD_KEYS: usize = 4_000;

// Runs only inside the child process: writes and flushes, then exits so the
// parent reads filters built by a different process.
#[test]
fn child_writer() {
    let Ok(dir) = std::env::var(CHILD_ENV) else {
        return;
    };
    let db = Engine::open(&dir).unwrap();
    for i in 0..CHILD_KEYS {
        let key = format!("xproc:{i}");
        db.put(&key, &value_for(&key)).unwrap();
        if i % 1_000 == 999 {
            db.flush().unwrap();
        }
    }
    db.flush().unwrap();
    assert!(db.sstable_count().unwrap() >= 1);
}

// (a) filters written by one process are read by another
#[test]
fn filter_written_by_another_process_never_rejects_present_keys() {
    let dir = fresh_dir("xproc");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_writer", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, &dir)
        .output()
        .expect("spawn child writer");
    assert!(output.status.success(), "child failed: {output:?}");

    let db = Engine::open(dir.to_str().unwrap()).unwrap();
    assert!(db.sstable_count().unwrap() >= 1, "child left no SSTables");
    let mut missing = Vec::new();
    for i in 0..CHILD_KEYS {
        let key = format!("xproc:{i}");
        match db.get(&key).unwrap() {
            Some(v) if v == value_for(&key) => {}
            other => missing.push((key, other)),
        }
    }
    assert!(
        missing.is_empty(),
        "{} keys lost across processes, first: {:?}",
        missing.len(),
        &missing[..missing.len().min(5)]
    );
    // absent keys still read as absent
    for i in 0..1_000 {
        assert_eq!(db.get(&format!("absent:{i}")).unwrap(), None);
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

// (b) tombstones in a newer table shadow older values through compaction and reopen
#[test]
fn flushed_deletes_shadow_older_tables_across_compaction_and_reopen() {
    let dir = fresh_dir("tombstones");
    let path = dir.to_str().unwrap().to_string();
    const N: usize = 1_200;
    let key = |i: usize| format!("k{i:06}");
    {
        let db = Engine::open(&path).unwrap();
        for i in 0..N {
            db.put(&key(i), "old").unwrap();
        }
        db.flush().unwrap();
        // newer table: delete every third key, overwrite every fifth
        for i in 0..N {
            if i % 3 == 0 {
                db.delete(&key(i)).unwrap();
            } else if i % 5 == 0 {
                db.put(&key(i), "new").unwrap();
            }
        }
        db.flush().unwrap();
        // tombstones for keys that never existed must not invent anything
        for i in N..N + 100 {
            db.delete(&key(i)).unwrap();
        }
        db.flush().unwrap();
        assert!(db.sstable_count().unwrap() >= 2);
    }
    let expect = |i: usize| -> Option<String> {
        if i >= N || i.is_multiple_of(3) {
            None
        } else if i.is_multiple_of(5) {
            Some("new".into())
        } else {
            Some("old".into())
        }
    };
    let check = |db: &Engine, stage: &str| {
        for i in 0..N + 100 {
            assert_eq!(
                db.get(&key(i)).unwrap(),
                expect(i),
                "{stage}: key {}",
                key(i)
            );
        }
        let live = db.scan().unwrap().iter().unwrap().count();
        let want = (0..N).filter(|&i| expect(i).is_some()).count();
        assert_eq!(live, want, "{stage}: scan count");
    };
    {
        let db = Engine::open(&path).unwrap();
        check(&db, "reopen before compaction");
        db.compact().unwrap();
        check(&db, "after compaction");
    }
    {
        let db = Engine::open(&path).unwrap();
        check(&db, "reopen after compaction");
        // resurrect after compaction: a stale filter must not hide the new value
        db.put(&key(0), "back").unwrap();
        db.flush().unwrap();
        db.compact().unwrap();
    }
    let db = Engine::open(&path).unwrap();
    assert_eq!(db.get(&key(0)).unwrap(), Some("back".into()));
    assert_eq!(db.get(&key(3)).unwrap(), None);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

// (c) adversarially similar keys: zero false negatives at 10k+
#[test]
fn adversarially_similar_keys_have_no_false_negatives() {
    let dir = fresh_dir("similar");
    let path = dir.to_str().unwrap().to_string();
    let mut keys: Vec<String> = vec![String::new()];
    // keys starting with NUL are reserved (#127); 1 is the lowest user byte
    for b in 1u8..=255 {
        keys.push(char::from(b).to_string());
        keys.push(format!("{}{}", char::from(b), char::from(b)));
    }
    let prefix = "p".repeat(4_000);
    for i in 0..1_000 {
        keys.push(format!("{prefix}{i}"));
    }
    for i in 0..1_000 {
        keys.push("a".repeat(i % 300 + 1) + &"\u{0}".repeat(i / 300));
    }
    let uni = [
        "東京",
        "🔑",
        "é",
        "e\u{301}",
        "\u{feff}",
        "\u{10ffff}",
        "ß",
        "Ω",
    ];
    for i in 0..1_000 {
        keys.push(format!("{}{i}", uni[i % uni.len()]));
    }
    keys.sort();
    keys.dedup();
    // every write is fsynced, so this stays near 3.5k keys; the 10k-key
    // no-false-negative check runs against the filter directly in bloom.rs
    assert!(keys.len() >= 3_000, "only {} keys", keys.len());

    {
        let db = Engine::open(&path).unwrap();
        for k in &keys {
            db.put(k, &value_for(k)).unwrap();
        }
        db.flush().unwrap();
    }
    let lost = |db: &Engine| -> Vec<String> {
        keys.iter()
            .filter(|k| db.get(k).unwrap().as_deref() != Some(value_for(k).as_str()))
            .map(|k| format!("{:?}", k.chars().take(40).collect::<String>()))
            .collect()
    };
    let db = Engine::open(&path).unwrap();
    let missing = lost(&db);
    assert!(
        missing.is_empty(),
        "{} false negatives after reopen: {:?}",
        missing.len(),
        &missing[..missing.len().min(10)]
    );
    db.compact().unwrap();
    let missing = lost(&db);
    assert!(
        missing.is_empty(),
        "{} false negatives after compaction: {:?}",
        missing.len(),
        &missing[..missing.len().min(10)]
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
