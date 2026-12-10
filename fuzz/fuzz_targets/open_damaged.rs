//! A real database's files, damaged by the input, then opened and used.
//!
//! The input is a script of edits over one file of a small, valid database
//! (WAL segments, MANIFEST, tables), so most of the structure survives and
//! the parsers behind each header get exercised; checksums pass under
//! `cfg(fuzzing)`. Whatever the damage, opening, reading, writing, flushing,
//! compacting and reopening must return errors, never panic, hang or run
//! out of memory.
#![no_main]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use libfuzzer_sys::fuzz_target;
use youdaheDB::env::{Env, EnvRef, MemEnv};
use youdaheDB::{Engine, WriteBatch};

const DIR: &str = "/db";

// Flushed tables, a compacted table, tombstones, a batch, and a WAL tail.
fn valid_image() -> &'static BTreeMap<PathBuf, Vec<u8>> {
    static IMAGE: OnceLock<BTreeMap<PathBuf, Vec<u8>>> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let mem = Arc::new(MemEnv::new(1));
        let env: EnvRef = mem.clone();
        let db = Engine::open_with_env(&env, DIR).unwrap();
        for i in 0..40 {
            db.put(&format!("k{i:02}"), &format!("v{i}")).unwrap();
        }
        db.flush().unwrap();
        for i in (0..40).step_by(3) {
            db.delete(&format!("k{i:02}")).unwrap();
        }
        db.flush().unwrap();
        db.compact().unwrap();
        for i in 0..20 {
            db.put(&format!("k{i:02}"), &"x".repeat(i * 10)).unwrap();
        }
        let mut batch = WriteBatch::new();
        batch.put("b1", "1").delete("k05").put("b2", "2");
        db.write(batch).unwrap();
        db.flush().unwrap();
        db.put("tail", "only in the wal").unwrap();
        drop(db);
        mem.image()
    })
}

fn damage(file: &mut Vec<u8>, script: &[u8]) {
    for op in script.chunks_exact(4).take(64) {
        let pos = u16::from_le_bytes([op[1], op[2]]) as usize;
        let val = op[3];
        match op[0] % 4 {
            0 if !file.is_empty() => {
                let i = pos % file.len();
                file[i] = val;
            }
            1 => file.truncate(pos % (file.len() + 1)),
            2 => {
                let i = pos % (file.len() + 1);
                file.insert(i, val);
            }
            3 if !file.is_empty() => {
                let i = pos % file.len();
                file[i] ^= val;
            }
            _ => {}
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&pick, script)) = data.split_first() else {
        return;
    };
    let mem = Arc::new(MemEnv::new(2));
    let env: EnvRef = mem.clone();
    env.create_dir_all(Path::new(DIR)).unwrap();
    let image = valid_image();
    let target = pick as usize % image.len();
    for (n, (path, bytes)) in image.iter().enumerate() {
        let mut bytes = bytes.clone();
        if n == target {
            damage(&mut bytes, script);
        }
        mem.write_all(path, &bytes).unwrap();
    }

    let Ok(db) = Engine::open_with_env(&env, DIR) else {
        return;
    };
    if let Ok(scan) = db.scan() {
        if let Ok(entries) = scan.iter() {
            for entry in entries.take(10_000) {
                if entry.is_err() {
                    break;
                }
            }
        }
    }
    for key in ["k00", "k05", "k21", "k39", "b1", "tail", "zz"] {
        let _ = db.get(key);
    }
    let _ = db.put("after", "the damage");
    let _ = db.flush();
    let _ = db.compact();
    drop(db);
    if let Ok(db) = Engine::open_with_env(&env, DIR) {
        let _ = db.get("after");
    }
});
