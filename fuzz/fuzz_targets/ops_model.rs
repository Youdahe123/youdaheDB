//! Operation sequences against a model.
//!
//! Each 3-byte chunk of the input is one operation (put, delete, batch,
//! flush, compact, or close-and-reopen, with or without a simulated crash)
//! on a `MemEnv`. Every call must succeed, every get must match a `BTreeMap`
//! that saw the same acknowledged writes, and after each reopen a full scan
//! must equal the model exactly: acknowledged writes survive a crash.
#![no_main]

use std::collections::BTreeMap;
use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use youdaheDB::env::{EnvRef, MemEnv};
use youdaheDB::{Engine, WriteBatch};

const DIR: &str = "/db";

fn check_scan(db: &Engine, model: &BTreeMap<String, String>, when: &str) {
    let scan = db.scan().unwrap();
    let got: BTreeMap<String, String> = scan.iter().unwrap().map(|e| e.unwrap()).collect();
    assert_eq!(&got, model, "{when}: scan differs from the model");
}

fuzz_target!(|data: &[u8]| {
    let mem = Arc::new(MemEnv::new(3));
    let env: EnvRef = mem.clone();
    let mut db = Engine::open_with_env(&env, DIR).unwrap();
    let mut model: BTreeMap<String, String> = BTreeMap::new();
    for (n, op) in data.chunks(3).take(400).enumerate() {
        let a = op.get(1).copied().unwrap_or(0);
        let b = op.get(2).copied().unwrap_or(0);
        let key = format!("k{:02}", a % 48);
        match op[0] % 10 {
            0..=3 => {
                let value = format!("{n}-{}", "v".repeat(b as usize * 4));
                db.put(&key, &value).unwrap();
                model.insert(key.clone(), value);
            }
            4 | 5 => {
                db.delete(&key).unwrap();
                model.remove(&key);
            }
            6 => {
                let mut batch = WriteBatch::new();
                for j in 0..(b % 6) {
                    let k = format!("k{:02}", (a as usize + j as usize * 7) % 48);
                    if j % 3 == 2 {
                        batch.delete(&k);
                        model.remove(&k);
                    } else {
                        let v = format!("{n}.{j}");
                        batch.put(&k, &v);
                        model.insert(k, v);
                    }
                }
                db.write(batch).unwrap();
            }
            7 => db.flush().unwrap(),
            8 => db.compact().unwrap(),
            _ => {
                drop(db);
                if b % 2 == 0 {
                    mem.crash();
                }
                db = Engine::open_with_env(&env, DIR).unwrap();
                check_scan(&db, &model, "after reopen");
            }
        }
        assert_eq!(db.get(&key).unwrap().as_ref(), model.get(&key), "get {key}");
    }
    check_scan(&db, &model, "at the end");
});
