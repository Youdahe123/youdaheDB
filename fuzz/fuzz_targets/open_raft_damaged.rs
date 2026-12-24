//! Raft storage (#23), damaged by the input, then opened and used.
//!
//! Like `open_damaged`: the input edits one file of a small, valid Raft
//! directory (the state, a segment with several frames, and a segment left
//! by a truncation in the middle of a frame); checksums pass under
//! `cfg(fuzzing)`. Whatever the damage, opening, reading, writing and
//! reopening must return errors, never panic, hang or run out of memory.
#![no_main]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use libfuzzer_sys::fuzz_target;
use youdaheDB::env::{EnvRef, MemEnv};
use youdaheDB::raft::{Entry, HardState, RaftStorage};

const DIR: &str = "/raft";

fn e(term: u64, index: u64, data: &str) -> Entry {
    Entry {
        term,
        index,
        data: data.as_bytes().to_vec(),
    }
}

fn valid_image() -> &'static BTreeMap<PathBuf, Vec<u8>> {
    static IMAGE: OnceLock<BTreeMap<PathBuf, Vec<u8>>> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let mem = Arc::new(MemEnv::new(1));
        let env: EnvRef = mem.clone();
        let mut s = RaftStorage::open(&env, Path::new(DIR), 1).unwrap();
        s.set_hard_state(HardState {
            term: 3,
            voted_for: Some(2),
        })
        .unwrap();
        s.append(&[e(1, 1, "a"), e(1, 2, "bb"), e(2, 3, "ccc")])
            .unwrap();
        s.append(&[e(2, 4, "dddd")]).unwrap();
        s.append(&[e(3, 5, "e"), e(3, 6, "ff"), e(3, 7, "")])
            .unwrap();
        // mid-frame: the kept entries go to a new segment
        s.truncate_from(6).unwrap();
        s.append(&[e(3, 6, "new")]).unwrap();
        drop(s);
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
    env.create_dir_all(Path::new(DIR), 1).unwrap();
    let image = valid_image();
    let target = pick as usize % image.len();
    for (n, (path, bytes)) in image.iter().enumerate() {
        let mut bytes = bytes.clone();
        if n == target {
            damage(&mut bytes, script);
        }
        mem.write_all(path, &bytes).unwrap();
    }

    let Ok(mut s) = RaftStorage::open(&env, Path::new(DIR), 1) else {
        return;
    };
    let (first, last) = (s.first_index(), s.last_index());
    if last >= first {
        let _ = s.entries(first, last + 1, usize::MAX);
    }
    for i in [0, 1, 3, last, last.saturating_add(1)] {
        let _ = s.term_at(i);
    }
    let hs = s.hard_state();
    if let Some(term) = hs.term.checked_add(1) {
        let _ = s.set_hard_state(HardState {
            term,
            voted_for: None,
        });
        let next = s.last_index() + 1;
        let _ = s.append(&[e(term, next, "after")]);
    }
    let _ = s.truncate_from(2);
    drop(s);
    if let Ok(s) = RaftStorage::open(&env, Path::new(DIR), 1) {
        let _ = s.last_index();
    }
});
