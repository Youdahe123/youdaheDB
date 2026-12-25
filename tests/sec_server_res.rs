//! Resource-exhaustion tests for the TCP server (#19), measured on this
//! process (RSS, thread count), so they run one at a time in their own binary. Unix only: they measure with `ps`.
#![cfg(unix)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use youdaheDB::env::std_env;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{self, Request, Response};
use youdaheDB::Engine;

static SERIAL: Mutex<()> = Mutex::new(());

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ydb-sec-res-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TestDir(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn start(tag: &str, tweak: impl FnOnce(&mut ServerConfig)) -> (TestDir, Engine, Server) {
    let dir = TestDir::new(tag);
    let engine = Engine::open(dir.0.to_str().unwrap()).unwrap();
    let mut cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    tweak(&mut cfg);
    let server = Server::start(engine.clone(), &std_env(), cfg).unwrap();
    (dir, engine, server)
}

fn ps(field: &str) -> String {
    let out = Command::new("ps")
        .args(["-o", field, "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

fn rss_kib() -> u64 {
    ps("rss=").trim().parse().unwrap()
}

fn threads() -> usize {
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        let line = s.lines().find(|l| l.starts_with("Threads:")).unwrap();
        return line[8..].trim().parse().unwrap();
    }
    // macOS: one line per thread, plus a header
    let out = Command::new("ps")
        .args(["-M", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().lines().count() - 1
}

fn connect(server: &Server) -> TcpStream {
    try_connect(server).expect("Welcome")
}

fn try_connect(server: &Server) -> Option<TcpStream> {
    let mut s = TcpStream::connect_timeout(&server.local_addr(), Duration::from_secs(2)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let hello = Request::Hello {
        min_version: 1,
        max_version: 1,
        capabilities: 0,
        mechanism: "NONE".into(),
    };
    s.write_all(&hello.encode(0)).unwrap();
    let f = wire::read_frame(&mut s, wire::MAX_RESPONSE_FRAME).unwrap();
    match Response::decode(f.kind, &f.body).unwrap() {
        Response::Welcome { .. } => Some(s),
        _ => None,
    }
}

// memory_budget is 8 MiB ("memory for request bodies and SCAN pages, all
// connections together"), yet 32 clients that never read pin a ~4 MiB page
// and its ~4 MiB encoding each.
#[test]
fn scan_pages_of_non_readers_stay_inside_the_budget() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let budget = 8 << 20;
    let (_d, engine, server) = start("mem", |cfg| cfg.memory_budget = budget);
    let v = "v".repeat(8 << 10);
    for i in 0..1000 {
        engine.put(&format!("k{i:04}"), &v).unwrap();
    }
    let before = rss_kib();
    let mut stuck = Vec::new();
    let mut busy = 0;
    for i in 0..32 {
        // the Hello itself can be told BUSY while pages are being built
        let Some(mut s) = try_connect(&server) else {
            busy += 1;
            continue;
        };
        let scan = Request::Scan {
            start: None,
            end: None,
            limit: 1000,
        };
        s.write_all(&scan.encode(i)).unwrap();
        stuck.push(s);
        // let the page be built and the reservation returned
        std::thread::sleep(Duration::from_millis(250));
    }
    std::thread::sleep(Duration::from_millis(500));
    // a BUSY answer is small and fits the socket buffer: count them
    for s in &mut stuck {
        s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut head = [0u8; 11];
        if s.read_exact(&mut head).is_ok() && head[4] == wire::kind::ERROR {
            busy += 1;
        }
    }
    let grew = rss_kib().saturating_sub(before) / 1024;
    eprintln!("budget 8 MiB: 32 non-reading SCANs, {busy} BUSY, RSS grew {grew} MiB");
    assert!(
        grew < 64,
        "RSS grew {grew} MiB with an 8 MiB budget ({busy} of 32 told BUSY)"
    );
}

#[test]
fn connect_storms_leak_no_threads_or_slots() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_d, _e, server) = start("storm", |cfg| {
        cfg.max_connections = 32;
        cfg.handshake_timeout = Duration::from_millis(300);
    });
    std::thread::sleep(Duration::from_millis(100));
    let base = threads();
    let addr = server.local_addr();
    let mut peak = 0;
    for round in 0..10 {
        // half drop at once, half send junk and linger
        let held: Vec<TcpStream> = (0..60)
            .filter_map(|i| {
                let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
                if (i + round) % 2 == 0 {
                    let _ = s.write_all(&[0xFF, 0xFF, 0xFF, 0x7F, 1, 0]);
                    Some(s)
                } else {
                    None
                }
            })
            .collect();
        peak = peak.max(threads());
        drop(held);
    }
    let t = Instant::now();
    while server.connections() > 0 || threads() > base + 1 {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "{} conns, {} threads (base {base})",
            server.connections(),
            threads()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("storm: base {base} threads, peak {peak}, cap 32 + accept");
    assert!(peak <= base + 33, "peak {peak} threads over the cap");
    let mut s = connect(&server);
    s.write_all(&Request::Ping.encode(1)).unwrap();
    let f = wire::read_frame(&mut s, wire::MAX_RESPONSE_FRAME).unwrap();
    assert_eq!(Response::decode(f.kind, &f.body).unwrap(), Response::Pong);
}
