#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! Random graph writes until killed, for the graph crash harness (#97).
//!
//! usage: `graph_crash_writer <data-dir> <seed> [writers]`
//!
//! A small id space makes node removals cascade over many edges, and padded
//! properties fill the memtable so flushes and compactions run under it.
//! Prints one line per acked operation.
use std::io;
use youdaheDB::graph::GraphError;
use youdaheDB::json::{self, Limits};
use youdaheDB::Engine;

const NODES: u64 = 40;
const LABELS: [&str; 3] = ["A", "B", "C"];
const PAD: usize = 8192;

fn usage(message: &str) -> ! {
    eprintln!("{message}\nusage: graph_crash_writer <data-dir> <seed> [writers]");
    std::process::exit(2);
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = args
        .next()
        .unwrap_or_else(|| usage("missing data directory"));
    let seed: u64 = match args.next().map(|s| s.parse()) {
        Some(Ok(n)) => n,
        _ => usage("seed must be an integer"),
    };
    let writers: u64 = match args.next().map(|s| s.parse()) {
        None => 4,
        Some(Ok(n)) if n > 0 => n,
        _ => usage("writers must be a positive integer"),
    };
    let db = Engine::open(&dir)?;
    let props = json::parse(
        &format!(r#"{{"pad":"{}"}}"#, "x".repeat(PAD)),
        Limits::default(),
    )
    .expect("valid JSON");

    std::thread::scope(|s| {
        let handles: Vec<_> = (0..writers)
            .map(|t| {
                let (db, props) = (&db, &props);
                s.spawn(move || -> io::Result<()> {
                    // xorshift; never zero
                    let mut r = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (t + 1);
                    let mut next = move || {
                        r ^= r << 13;
                        r ^= r >> 7;
                        r ^= r << 17;
                        r
                    };
                    loop {
                        let a = format!("n{}", next() % NODES);
                        let b = format!("n{}", next() % NODES);
                        let label = LABELS[(next() % 3) as usize];
                        let res = match next() % 10 {
                            0 => db.graph_remove_node("g", &a).map(|_| "rmnode"),
                            1 => db.graph_remove_edge("g", &a, label, &b).map(|_| "rmedge"),
                            2 | 3 => db.graph_add_node("g", &a, props).map(|_| "node"),
                            _ => db.graph_add_edge("g", &a, label, &b, props).map(|_| "edge"),
                        };
                        match res {
                            Ok(op) => println!("{op}"),
                            Err(GraphError::NotFound(_)) => {}
                            Err(GraphError::Io(e)) => return Err(e),
                            Err(e) => return Err(io::Error::other(e.to_string())),
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("writer thread panicked")?;
        }
        Ok(())
    })
}
