//! What a batch saves over the wire (#212): one writer loading 1 KiB
//! documents, by batch size, with and without an index, and what a second
//! writer waits meanwhile.
//!
//!   cargo test --release --test bench_batch -- --ignored --nocapture
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use youdaheDB::client::{Batch, Client};
use youdaheDB::env::std_env;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::Engine;

const RUN: Duration = Duration::from_secs(4);

// documents per second, and the second writer's median and p99 put
fn run(size: usize, index: bool, second: bool) -> (f64, Option<(Duration, Duration)>) {
    let dir = std::env::temp_dir().join(format!("ydb-bench-batch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = Engine::open(dir.to_str().unwrap()).unwrap();
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    let server = Server::start(engine, &std_env(), cfg).unwrap();
    let addr = server.local_addr();
    let mut c = Client::connect(addr).unwrap();
    if index {
        c.create_index("load", "n").unwrap();
        while c.indexes("load").unwrap()[0].1 != r#"{"state":"ready"}"# {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let pad = "x".repeat(1000);
    let stop = AtomicBool::new(false);
    let result = std::thread::scope(|s| {
        let other = second.then(|| {
            s.spawn(|| {
                let mut c = Client::connect(addr).unwrap();
                let mut took = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let t = Instant::now();
                    c.upsert("other", "x", r#"{"a":1}"#).unwrap();
                    took.push(t.elapsed());
                }
                took.sort();
                (took[took.len() / 2], took[took.len() * 99 / 100])
            })
        });
        let (start, mut n) = (Instant::now(), 0usize);
        while start.elapsed() < RUN {
            let doc = |n: usize| format!(r#"{{"n":{n},"pad":"{pad}"}}"#);
            if size == 0 {
                c.upsert("load", &n.to_string(), &doc(n)).unwrap();
                n += 1;
            } else {
                let mut b = Batch::new();
                for _ in 0..size {
                    b.upsert("load", &n.to_string(), &doc(n));
                    n += 1;
                }
                c.write(&b).unwrap();
            }
        }
        let rate = n as f64 / start.elapsed().as_secs_f64();
        stop.store(true, Ordering::Relaxed);
        (rate, other.map(|h| h.join().unwrap()))
    });
    server.shutdown();
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

#[test]
#[ignore = "a benchmark"]
fn batches_against_single_writes() {
    println!("| documents per batch | docs/s | docs/s, one index | second writer p50 | p99 |");
    println!("|---|---|---|---|---|");
    for size in [0, 1, 10, 100, 1000] {
        let (plain, _) = run(size, false, false);
        let (indexed, _) = run(size, true, false);
        let (_, lat) = run(size, false, true);
        let (p50, p99) = lat.unwrap();
        let name = if size == 0 {
            "no batch".into()
        } else {
            size.to_string()
        };
        println!("| {name} | {plain:.0} | {indexed:.0} | {p50:.1?} | {p99:.1?} |");
    }
}
