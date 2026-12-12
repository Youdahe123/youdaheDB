//! #128 benchmark: indexed find vs a full scan, backfill speed, and insert
//! throughput with 0, 1 and 4 indexes. Not part of the normal run:
//!
//! ```text
//! YDB_BENCH_DOCS=1000000 cargo test --release --test bench_index -- --ignored --nocapture
//! ```
//!
//! Documents are written by 64 threads so group commit shares fsyncs, as a
//! busy server would.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::time::{Duration, Instant};

use youdaheDB::docs::{Cond, IndexState};
use youdaheDB::json::{parse, Limits, Value};
use youdaheDB::Engine;

const WRITERS: usize = 64;

fn doc(i: usize) -> Value {
    let text = format!(
        r#"{{"k":{},"name":"user {i}","age":{},"city":"{}","tags":["t{}","t{}"],"bio":"{}"}}"#,
        i % 10_000,
        i % 90,
        ["Oslo", "Lima", "Pune", "Kyiv"][i % 4],
        i % 50,
        i % 7,
        "x".repeat(100)
    );
    parse(&text, Limits::default()).unwrap()
}

// inserts ids [from, to) with WRITERS threads; returns docs/s
fn load(e: &Engine, coll: &str, from: usize, to: usize) -> f64 {
    let t = Instant::now();
    std::thread::scope(|s| {
        for w in 0..WRITERS {
            let e = e.clone();
            s.spawn(move || {
                let mut i = from + w;
                while i < to {
                    e.doc_insert(coll, &format!("{i:08}"), &doc(i)).unwrap();
                    i += WRITERS;
                }
            });
        }
    });
    (to - from) as f64 / t.elapsed().as_secs_f64()
}

fn settle(e: &Engine, coll: &str) {
    while e
        .indexes(coll)
        .unwrap()
        .iter()
        .any(|d| matches!(d.state, IndexState::Building | IndexState::Dropping))
    {
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "a benchmark: run with --ignored --release"]
fn bench_indexes() {
    let n: usize = std::env::var("YDB_BENCH_DOCS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000);
    let dir = std::env::temp_dir().join(format!("ydb-bench-index-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let e = Engine::open(dir.to_str().unwrap()).unwrap();

    let rate0 = load(&e, "c", 0, n);
    println!("load {n} docs, no index: {rate0:.0} docs/s");

    let t = Instant::now();
    e.create_index("c", "k").unwrap();
    settle(&e, "c");
    let backfill = t.elapsed();
    println!(
        "backfill index on k: {:.1} s, {:.0} docs/s",
        backfill.as_secs_f64(),
        n as f64 / backfill.as_secs_f64()
    );

    let want = Cond::Eq(parse("42", Limits::default()).unwrap());
    let t = Instant::now();
    let mut found = 0;
    let mut after: Option<String> = None;
    loop {
        let p = e
            .find("c", "k", &want, after.as_deref(), 1000, 4 << 20)
            .unwrap();
        found += p.rows.len();
        match p.next {
            Some(nx) => after = Some(nx),
            None => break,
        }
    }
    let indexed = t.elapsed();
    let t = Instant::now();
    let mut scanned = 0;
    let mut after: Option<String> = None;
    loop {
        let page = e.doc_scan("c", after.as_deref(), 10_000).unwrap();
        let Some((last, _)) = page.last() else { break };
        after = Some(last.clone());
        scanned += page
            .iter()
            .filter(|(_, d)| d.get("k").is_some_and(|k| k.to_json() == "42"))
            .count();
    }
    let full = t.elapsed();
    assert_eq!(found, scanned);
    println!(
        "find k = 42 ({found} docs): index {:.2} ms, full scan {:.0} ms ({:.0}x)",
        indexed.as_secs_f64() * 1e3,
        full.as_secs_f64() * 1e3,
        full.as_secs_f64() / indexed.as_secs_f64()
    );

    let extra = (n / 10).max(10_000);
    let rate1 = load(&e, "c", n, n + extra);
    for p in ["age", "city", "tags"] {
        e.create_index("c", p).unwrap();
    }
    settle(&e, "c");
    let rate4 = load(&e, "c", n + extra, n + 2 * extra);
    println!(
        "insert {extra} more: 1 index {rate1:.0} docs/s, 4 indexes {rate4:.0} docs/s (none: {rate0:.0})"
    );
    drop(e);
    let _ = std::fs::remove_dir_all(&dir);
}
