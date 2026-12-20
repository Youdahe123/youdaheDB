//! Closing the connection stops a running SELECT on the server (#135), the
//! way the desktop app's Cancel button does it.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use youdaheDB::client::Client;
use youdaheDB::env::std_env;
use youdaheDB::json;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::Engine;

#[test]
fn a_select_ends_soon_after_its_client_leaves() {
    let dir = std::env::temp_dir().join(format!("ydb-sql-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = Engine::open(dir.to_str().unwrap()).unwrap();
    // few rows, each slow to parse: about 10 pages of 1 MiB
    let doc = format!(r#"{{"n":[{}0]}}"#, "1,".repeat(90_000));
    let doc = json::parse(&doc, json::Limits::default()).unwrap();
    for i in 0..60 {
        engine.doc_insert("big", &format!("{i:03}"), &doc).unwrap();
    }
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    let server = Server::start(engine, &std_env(), cfg).unwrap();
    let addr = server.local_addr();
    const SLOW: &str = "SELECT id FROM big WHERE id = 'none'";

    let mut c = Client::connect(addr).unwrap();
    let start = Instant::now();
    assert!(c.sql(SLOW, "[]").unwrap().contains(r#""scanned":60"#));
    let full = start.elapsed();
    drop(c);

    // a stalled machine can miss the time once, a server that scans on always does
    let mut tries = Vec::new();
    let stopped = (0..3).any(|_| {
        let mut c = Client::connect(addr).unwrap();
        let cancel = c.interrupt_handle().unwrap();
        let query = thread::spawn(move || c.sql(SLOW, "[]"));
        thread::sleep(full / 10);
        let cancelled = Instant::now();
        cancel();
        while server.connections() > 0 && cancelled.elapsed() < full * 3 {
            thread::sleep(Duration::from_millis(1));
        }
        tries.push(cancelled.elapsed());
        query.join().unwrap().is_err() && tries[tries.len() - 1] < full / 2
    });
    assert!(
        stopped,
        "still scanning {tries:?} after each cancel; a whole scan takes {full:?}"
    );

    let mut c = Client::connect(addr).unwrap();
    assert!(c
        .sql("SELECT id FROM big LIMIT 1", "[]")
        .unwrap()
        .contains("000"));
    server.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
