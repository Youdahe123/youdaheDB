//! QA's adversarial tests for the TCP server and wire protocol v1 (#19),
//! over real loopback sockets.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{self, Read, Seek, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use youdaheDB::env::{
    std_env, Env, EnvFile, EnvLock, EnvRef, EnvStream, EnvThread, MemEnv, ThreadBody,
};
use youdaheDB::log::Logger;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{
    self, kind, ErrorCode, Request, Response, HEADER_LEN, MAX_HELLO_FRAME, MAX_KEY_LEN,
    MAX_SCAN_BYTES, MAX_VALUE_LEN,
};
use youdaheDB::Engine;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "youdahedb-qa-server-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TestDir(path)
    }
    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn cfg(tweak: impl FnOnce(&mut ServerConfig)) -> ServerConfig {
    let mut c = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        handshake_timeout: Duration::from_secs(3),
        idle_timeout: Duration::from_secs(10),
        frame_timeout: Duration::from_secs(3),
        write_timeout: Duration::from_secs(5),
        ..ServerConfig::default()
    };
    tweak(&mut c);
    c
}

fn start(tweak: impl FnOnce(&mut ServerConfig)) -> (TestDir, Engine, Server) {
    let dir = TestDir::new();
    let engine = Engine::open(dir.path()).unwrap();
    let server = Server::start(engine.clone(), &std_env(), cfg(tweak)).unwrap();
    (dir, engine, server)
}

fn quick(c: &mut ServerConfig) {
    c.handshake_timeout = Duration::from_millis(300);
    c.frame_timeout = Duration::from_millis(300);
    c.idle_timeout = Duration::from_millis(500);
}

fn raw(kind: u8, flags: u8, id: u32, body: &[u8]) -> Vec<u8> {
    let mut f = ((HEADER_LEN + body.len()) as u32).to_le_bytes().to_vec();
    f.push(kind);
    f.push(flags);
    f.extend(id.to_le_bytes());
    f.extend(body);
    f
}

fn splitmix(s: &mut u64) -> u64 {
    *s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

struct Client {
    s: Box<dyn EnvStream>,
    next_id: u32,
}

impl Client {
    fn raw_at(addr: SocketAddr) -> io::Result<Client> {
        let s = std_env().connect(addr, Duration::from_secs(2))?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        Ok(Client { s, next_id: 100 })
    }
    fn raw(server: &Server) -> Client {
        Client::raw_at(server.local_addr()).unwrap()
    }
    fn connect(server: &Server) -> Client {
        let mut c = Client::raw(server);
        assert!(matches!(
            c.call(&hello(1, 1)),
            Response::Welcome { version: 1, .. }
        ));
        c
    }
    fn send(&mut self, req: &Request) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.s.write_all(&req.encode(id)).unwrap();
        id
    }
    fn recv(&mut self) -> io::Result<(u32, Response)> {
        let f = wire::read_frame(&mut self.s, wire::MAX_RESPONSE_FRAME)?;
        Ok((f.id, Response::decode(f.kind, &f.body)?))
    }
    fn call(&mut self, req: &Request) -> Response {
        let id = self.send(req);
        let (got, resp) = self.recv().unwrap();
        assert_eq!(got, id, "response id");
        resp
    }
    fn closed(&mut self) -> bool {
        let mut buf = [0u8; 4096];
        loop {
            match self.s.read(&mut buf) {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        // Windows says Aborted when our own write found it gone
                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    return true
                }
                Err(_) => return false,
            }
        }
    }
}

// The server refused and closed without reading what we sent. That resets the
// connection, and Windows then drops the BUSY answer we hadn't read yet.
fn refused_unread(e: &io::Error) -> bool {
    cfg!(windows)
        && matches!(
            e.kind(),
            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
        )
}

fn hello(min: u16, max: u16) -> Request {
    Request::Hello {
        min_version: min,
        max_version: max,
        capabilities: 0,
        mechanism: "NONE".into(),
    }
}
fn put(k: &str, v: &str) -> Request {
    Request::Put {
        key: k.into(),
        value: v.into(),
    }
}
fn get(k: &str) -> Request {
    Request::Get { key: k.into() }
}
fn scan(start: Option<&str>, end: Option<&str>, limit: u32) -> Request {
    Request::Scan {
        start: start.map(str::to_string),
        end: end.map(str::to_string),
        limit,
    }
}
fn code(r: Response) -> ErrorCode {
    match r {
        Response::Error { code, .. } => code,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn scan_all(
    c: &mut Client,
    start: Option<&str>,
    end: Option<&str>,
    limit: u32,
) -> Vec<(String, String)> {
    let mut all = Vec::new();
    let mut from = start.map(str::to_string);
    loop {
        match c.call(&scan(from.as_deref(), end, limit)) {
            Response::Rows { rows, next } => {
                assert!(!rows.is_empty() || next.is_none(), "empty page with a next");
                all.extend(rows);
                match next {
                    Some(n) => from = Some(n),
                    None => return all,
                }
            }
            other => panic!("{other:?}"),
        }
    }
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------- spec

#[test]
fn handshake_errors_echo_the_request_id_and_close() {
    let (_d, _e, server) = start(|_| {});
    for (min, max) in [(0u16, 0u16), (2, 1), (1, 0), (5, u16::MAX)] {
        let mut c = Client::raw(&server);
        c.s.write_all(&hello(min, max).encode(4242)).unwrap();
        let (id, r) = c.recv().unwrap();
        assert_eq!(
            (id, code(r)),
            (4242, ErrorCode::UNSUPPORTED_VERSION),
            "{min}..{max}"
        );
        assert!(c.closed());
    }
    // the widest range is fine, and Welcome carries the Hello's id
    let mut c = Client::raw(&server);
    c.s.write_all(&hello(0, u16::MAX).encode(77)).unwrap();
    assert_eq!(
        c.recv().unwrap(),
        (
            77,
            Response::Welcome {
                version: 4,
                capabilities: 0
            }
        )
    );
    // any request kind before Hello: HANDSHAKE_REQUIRED with its id, closed
    for k in [
        kind::PING,
        kind::GET,
        kind::SCAN,
        kind::AUTH,
        kind::STARTTLS,
        0x42,
    ] {
        let mut c = Client::raw(&server);
        c.s.write_all(&raw(k, 0, 9000 + k as u32, b"")).unwrap();
        let (id, r) = c.recv().unwrap();
        assert_eq!(
            (id, code(r)),
            (9000 + k as u32, ErrorCode::HANDSHAKE_REQUIRED)
        );
        assert!(c.closed());
    }
    // bad magic and a truncated Hello are refused, and the server closes
    for body in [
        &b"XDB\0\x01\0\x01\0\0\0\0\0\x04\0\0\0NONE"[..],
        &b"YDB\0\x01"[..],
    ] {
        let mut c = Client::raw(&server);
        c.s.write_all(&raw(kind::HELLO, 0, 5, body)).unwrap();
        let (id, r) = c.recv().unwrap();
        assert_eq!((id, code(r)), (5, ErrorCode::BAD_REQUEST));
        assert!(c.closed());
    }
}

#[test]
fn a_hello_with_flags_set_is_a_bad_request() {
    // protocol.md: "flags is reserved and must be 0. A request with any flag
    // set is answered BAD_REQUEST." Hello is a request.
    let (_d, _e, server) = start(|_| {});
    let mut c = Client::raw(&server);
    let mut f = hello(1, 1).encode(3);
    f[5] = 0x80;
    c.s.write_all(&f).unwrap();
    let (id, r) = c.recv().unwrap();
    assert_eq!(id, 3);
    assert_eq!(code(r), ErrorCode::BAD_REQUEST);
}

#[test]
fn frame_size_limits_are_exact() {
    let (_d, engine, server) = start(|_| {});
    // a Hello of exactly 4096 bytes is read (and fails on its mechanism)
    let fixed = 4 + 2 + 2 + 4 + 4;
    let mech = "M".repeat(MAX_HELLO_FRAME as usize - HEADER_LEN - fixed);
    let mut c = Client::raw(&server);
    c.s.write_all(
        &Request::Hello {
            min_version: 1,
            max_version: 1,
            capabilities: 0,
            mechanism: mech.clone(),
        }
        .encode(1),
    )
    .unwrap();
    assert_eq!(code(c.recv().unwrap().1), ErrorCode::AUTH_FAILED);
    assert!(c.closed());
    let mut c = Client::raw(&server);
    let over = mech + "M";
    c.s.write_all(
        &Request::Hello {
            min_version: 1,
            max_version: 1,
            capabilities: 0,
            mechanism: over,
        }
        .encode(1),
    )
    .unwrap();
    assert_eq!(code(c.recv().unwrap().1), ErrorCode::TOO_LARGE);
    assert!(c.closed());

    // after it: a 6-byte frame is fine; the largest legal PUT is accepted;
    // a value one byte over is TOO_LARGE and the connection stays
    let mut c = Client::connect(&server);
    c.s.write_all(&raw(kind::PING, 0, 1, b"")).unwrap();
    assert_eq!(c.recv().unwrap(), (1, Response::Pong));
    let big_k = "k".repeat(MAX_KEY_LEN);
    assert_eq!(
        c.call(&put(&big_k, &"v".repeat(MAX_VALUE_LEN))),
        Response::Ok
    );
    assert_eq!(
        code(c.call(&put("x", &"v".repeat(MAX_VALUE_LEN + 1)))),
        ErrorCode::TOO_LARGE
    );
    assert_eq!(
        code(c.call(&Request::Delete {
            key: big_k.clone() + "k"
        })),
        ErrorCode::TOO_LARGE
    );
    assert_eq!(c.call(&Request::Ping), Response::Pong);
    assert_eq!(
        engine.get(&big_k).unwrap().map(|v| v.len()),
        Some(MAX_VALUE_LEN)
    );
    assert_eq!(engine.get("x").unwrap(), None);
}

#[test]
fn pipelined_good_and_bad_requests_keep_order_and_ids() {
    let (_d, engine, server) = start(|_| {});
    let mut c = Client::connect(&server);
    let mut frames = Vec::new();
    let mut want: Vec<(u32, Option<ErrorCode>)> = Vec::new();
    for i in 0..300u32 {
        let id = 1_000_000 + i * 7;
        let (f, w) = match i % 8 {
            0 => (put(&format!("p{i:04}"), &i.to_string()).encode(id), None),
            1 => (raw(0x42, 0, id, b""), Some(ErrorCode::BAD_REQUEST)),
            2 => (raw(kind::PING, 2, id, b""), Some(ErrorCode::BAD_REQUEST)),
            3 => (
                raw(kind::GET, 0, id, &[2, 0, 0, 0, 0xFF, 0xFE]),
                Some(ErrorCode::BAD_REQUEST),
            ),
            4 => (get(&format!("p{:04}", i - 4)).encode(id), None),
            5 => (
                raw(kind::SCAN, 0, id, &[0, 0, 0, 0, 0, 0]),
                Some(ErrorCode::BAD_REQUEST),
            ),
            6 => (
                get(&"k".repeat(MAX_KEY_LEN + 1)).encode(id),
                Some(ErrorCode::TOO_LARGE),
            ),
            _ => (raw(kind::PING, 0, id, &[1]), Some(ErrorCode::BAD_REQUEST)), // trailing byte
        };
        frames.extend(f);
        want.push((id, w));
    }
    c.s.write_all(&frames).unwrap();
    for (i, (id, w)) in want.into_iter().enumerate() {
        let (got, r) = c.recv().unwrap();
        assert_eq!(got, id, "response {i}");
        match w {
            Some(ec) => assert_eq!(code(r), ec, "response {i}"),
            None if i % 8 == 4 => {
                assert_eq!(
                    r,
                    Response::Value(Some((i - 4).to_string())),
                    "response {i}"
                )
            }
            None => assert_eq!(r, Response::Ok, "response {i}"),
        }
    }
    // then a fatal frame after pipelined writes: those are answered first
    let mut c = Client::connect(&server);
    let mut buf = Vec::new();
    for i in 0..5 {
        buf.extend(put(&format!("before-bad-{i}"), "v").encode(i));
    }
    buf.extend(3u32.to_le_bytes());
    c.s.write_all(&buf).unwrap();
    for i in 0..5 {
        assert_eq!(c.recv().unwrap(), (i, Response::Ok));
    }
    assert_eq!(code(c.recv().unwrap().1), ErrorCode::BAD_FRAME);
    assert!(c.closed());
    assert_eq!(engine.get("before-bad-4").unwrap().as_deref(), Some("v"));
}

// ---------------------------------------------------------------- SCAN

#[test]
fn scan_edges_empty_db_reversed_range_nul_and_multibyte_keys() {
    let (_d, engine, server) = start(|_| {});
    let mut c = Client::connect(&server);
    assert_eq!(
        c.call(&scan(None, None, 5)),
        Response::Rows {
            rows: vec![],
            next: None
        }
    );
    // keys starting with NUL are reserved (#127): "\u{1}" is the first after them
    let keys = [
        "",
        "\u{1}",
        "\u{1}\0",
        "a",
        "a\0",
        "a\0\0",
        "a\0b",
        "ab",
        "é",
        "é\0",
        "éa",
        "日本",
        "日本\0",
        "日本語",
        "\u{10FFFF}",
        "\u{10FFFF}\0",
    ];
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(c.call(&put(k, &format!("v{i}"))), Response::Ok);
    }
    engine.flush().unwrap();
    assert_eq!(c.call(&put("a\0", "new")), Response::Ok); // memtable shadows table
    let want: Vec<(String, String)> = engine
        .scan()
        .unwrap()
        .iter()
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    assert_eq!(want.len(), keys.len());
    for limit in [1, 2, 3, 5, 16, 1000] {
        assert_eq!(scan_all(&mut c, None, None, limit), want, "limit {limit}");
    }
    // the last row of a full page ends in "\0": next is that key + "\0"
    match c.call(&scan(Some("a"), None, 2)) {
        Response::Rows { rows, next } => {
            assert_eq!(rows[1].0, "a\0");
            assert_eq!(next.as_deref(), Some("a\0\0"));
        }
        other => panic!("{other:?}"),
    }
    let mid = scan_all(&mut c, Some("a\0"), Some("é\0"), 1);
    let expect: Vec<_> = want
        .iter()
        .filter(|(k, _)| k.as_str() >= "a\0" && k.as_str() < "é\0")
        .cloned()
        .collect();
    assert_eq!(mid, expect);
    // reversed and equal bounds: no rows, no next, connection fine
    for (s, e) in [("z", "a"), ("a", "a"), ("日本", "a"), ("\0", "")] {
        assert_eq!(
            c.call(&scan(Some(s), Some(e), 10)),
            Response::Rows {
                rows: vec![],
                next: None
            }
        );
    }
    // a start past every key, and limit u32::MAX
    assert_eq!(
        c.call(&scan(Some("\u{10FFFF}\0\0"), None, u32::MAX)),
        Response::Rows {
            rows: vec![],
            next: None
        }
    );
    assert_eq!(c.call(&Request::Ping), Response::Pong);
}

// Reads one raw frame header and returns the length the server put on it.
fn response_len(c: &mut Client, req: &Request) -> u32 {
    c.send(req);
    let mut len = [0u8; 4];
    c.s.read_exact(&mut len).unwrap();
    u32::from_le_bytes(len)
}

#[test]
fn a_scan_page_never_exceeds_the_frame_limit_two_big_rows() {
    // protocol.md: frames longer than 4 MiB + 64 KiB + 256 are refused, in
    // both directions. A page stops once its keys and values *reach* 4 MiB,
    // so a row just under 4 MiB followed by a 4 MiB row makes an ~8 MiB page.
    let (_d, engine, server) = start(|_| {});
    engine.put("a", &"x".repeat(MAX_SCAN_BYTES - 100)).unwrap();
    engine.put("b", &"y".repeat(MAX_VALUE_LEN)).unwrap();
    let mut c = Client::connect(&server);
    let len = response_len(&mut c, &scan(None, None, 1000));
    assert!(
        len <= wire::MAX_RESPONSE_FRAME,
        "ROWS frame of {len} bytes, over MAX_RESPONSE_FRAME {}",
        wire::MAX_RESPONSE_FRAME
    );
}

#[test]
fn a_scan_page_never_exceeds_the_frame_limit_largest_row_with_next() {
    // the largest legal row (64 KiB key, 4 MiB value) plus its `next`
    // cursor (key + "\0", another 64 KiB) must fit the response cap
    let (_d, engine, server) = start(|_| {});
    engine
        .put(&"k".repeat(MAX_KEY_LEN), &"v".repeat(MAX_VALUE_LEN))
        .unwrap();
    engine.put("z", "after").unwrap();
    let mut c = Client::connect(&server);
    let len = response_len(&mut c, &scan(None, None, 1000));
    assert!(
        len <= wire::MAX_RESPONSE_FRAME,
        "ROWS frame of {len} bytes, over MAX_RESPONSE_FRAME {}",
        wire::MAX_RESPONSE_FRAME
    );
}

#[test]
fn concurrent_writes_during_paging_never_repeat_or_lose_acked_rows() {
    let (_d, engine, server) = start(|_| {});
    for i in 0..3_000 {
        engine.put(&format!("k{i:05}"), "seed").unwrap();
        if i % 1000 == 999 {
            engine.flush().unwrap();
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let addr = server.local_addr();
    let writers: Vec<_> = (0..3)
        .map(|w| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut c = Client::raw_at(addr).unwrap();
                assert!(matches!(c.call(&hello(1, 1)), Response::Welcome { .. }));
                let mut seed = w as u64 + 1;
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let i = splitmix(&mut seed) % 3_000;
                    let r = match n % 3 {
                        0 => c.call(&put(&format!("k{i:05}"), &format!("w{w}-{n}"))),
                        1 => c.call(&put(&format!("k{i:05}-new{w}"), "n")),
                        _ => c.call(&Request::Delete {
                            key: format!("k{i:05}-new{w}"),
                        }),
                    };
                    assert_eq!(r, Response::Ok);
                    n += 1;
                }
                n
            })
        })
        .collect();
    let mut c = Client::connect(&server);
    for limit in [13, 1000] {
        let rows = scan_all(&mut c, None, None, limit);
        for pair in rows.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "out of order or repeated: {:?}",
                (&pair[0].0, &pair[1].0)
            );
        }
        let seeded = rows.iter().filter(|(k, _)| k.len() == 6).count();
        assert_eq!(
            seeded, 3_000,
            "limit {limit}: a row acked before the scan is missing"
        );
    }
    stop.store(true, Ordering::Relaxed);
    let total: u64 = writers.into_iter().map(|t| t.join().unwrap()).sum();
    assert!(total > 0);
}

// ---------------------------------------------------------------- shutdown

#[test]
fn shutdown_while_a_client_is_mid_frame_and_pipelining() {
    let (_d, engine, server) = start(|_| {});
    let mut half = Client::connect(&server);
    let f = put("half", &"v".repeat(10_000)).encode(1);
    half.s.write_all(&f[..f.len() / 2]).unwrap();

    // a pipeliner: every PUT answered OK must be in the engine
    let addr = server.local_addr();
    let (welcomed, ready) = std::sync::mpsc::channel();
    let piper = std::thread::spawn(move || {
        let mut c = Client::raw_at(addr).unwrap();
        assert!(matches!(c.call(&hello(1, 1)), Response::Welcome { .. }));
        welcomed.send(()).unwrap();
        let mut acked = Vec::new();
        let mut buf = Vec::new();
        for i in 0..2_000u32 {
            buf.extend(put(&format!("pipe{i:05}"), "v").encode(i));
        }
        let _ = c.s.write_all(&buf);
        while let Ok((id, r)) = c.recv() {
            if r == Response::Ok {
                acked.push(id);
            } else {
                assert_eq!(code(r), ErrorCode::SHUTTING_DOWN);
            }
        }
        acked
    });
    // shut down mid-pipeline, not mid-handshake, however slow the machine
    ready.recv_timeout(Duration::from_secs(10)).unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let t = Instant::now();
    server.shutdown();
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "shutdown took {:?}",
        t.elapsed()
    );
    assert_eq!(server.connections(), 0);
    assert!(half.closed());
    assert_eq!(engine.get("half").unwrap(), None);
    let acked = piper.join().unwrap();
    for id in &acked {
        assert_eq!(
            engine.get(&format!("pipe{id:05}")).unwrap().as_deref(),
            Some("v"),
            "acked {id}"
        );
    }
}

#[test]
fn shutdown_wakes_a_scan_blocked_on_a_full_socket() {
    // write_timeout is a minute: if shutdown didn't wake the blocked write,
    // shutdown would wait for it
    let (_d, engine, server) = start(|c| c.write_timeout = Duration::from_secs(60));
    let value = "v".repeat(32 << 10);
    for i in 0..1_000 {
        engine.put(&format!("k{i:04}"), &value).unwrap();
    }
    let mut stuck = Client::connect(&server);
    for _ in 0..8 {
        stuck.send(&scan(None, None, 1000));
    }
    std::thread::sleep(Duration::from_millis(500));
    let t = Instant::now();
    server.shutdown();
    assert!(
        t.elapsed() < Duration::from_secs(3),
        "shutdown took {:?}",
        t.elapsed()
    );
    assert_eq!(server.connections(), 0);
}

#[test]
fn shutdown_racing_a_flood_of_connects() {
    let (_d, _e, server) = start(quick);
    let addr = server.local_addr();
    let stop = Arc::new(AtomicBool::new(false));
    let welcomed = Arc::new(AtomicUsize::new(0));
    let flood: Vec<_> = (0..8)
        .map(|_| {
            let (stop, welcomed) = (stop.clone(), welcomed.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Ok(mut c) = Client::raw_at(addr) else {
                        continue;
                    };
                    let _ = c.s.set_read_timeout(Some(Duration::from_secs(2)));
                    if c.s.write_all(&hello(1, 1).encode(1)).is_err() {
                        continue;
                    }
                    if let Ok((_, Response::Welcome { .. })) = c.recv() {
                        welcomed.fetch_add(1, Ordering::Relaxed);
                        let _ = c.s.write_all(&Request::Ping.encode(2));
                    }
                }
            })
        })
        .collect();
    wait_until("some connections", || welcomed.load(Ordering::Relaxed) > 20);
    let t = Instant::now();
    server.shutdown();
    assert!(
        t.elapsed() < Duration::from_secs(3),
        "shutdown took {:?}",
        t.elapsed()
    );
    assert_eq!(server.connections(), 0);
    stop.store(true, Ordering::Relaxed);
    for f in flood {
        f.join().unwrap();
    }
    assert!(std_env().connect(addr, Duration::from_millis(300)).is_err());
}

// ---------------------------------------------------------------- limits

#[test]
fn max_connections_holds_under_a_connect_storm() {
    const N: usize = 64;
    let (_d, _e, server) = start(|c| c.max_connections = 5);
    let addr = server.local_addr();
    let ready = Arc::new(Barrier::new(N + 1));
    let release = Arc::new(Barrier::new(N + 1));
    let storm: Vec<_> = (0..N)
        .map(|_| {
            let (ready, release) = (ready.clone(), release.clone());
            std::thread::spawn(move || {
                let mut c = Client::raw_at(addr).unwrap();
                let sent = c.s.write_all(&hello(1, 1).encode(1));
                let outcome = match sent.and_then(|_| c.recv()) {
                    Ok((_, Response::Welcome { .. })) => 'w',
                    Ok((
                        0,
                        Response::Error {
                            code: ErrorCode::BUSY,
                            ..
                        },
                    )) => 'b',
                    Err(e) if refused_unread(&e) => 'b',
                    other => panic!("{other:?}"),
                };
                ready.wait();
                release.wait();
                outcome
            })
        })
        .collect();
    ready.wait();
    assert!(server.connections() <= 5, "{} open", server.connections());
    release.wait();
    let outcomes: Vec<char> = storm.into_iter().map(|t| t.join().unwrap()).collect();
    let w = outcomes.iter().filter(|&&o| o == 'w').count();
    assert_eq!((w, N - w), (5, N - 5));
    wait_until("slots to free", || server.connections() == 0);
    let mut c = Client::connect(&server);
    assert_eq!(c.call(&Request::Ping), Response::Pong);
}

#[test]
fn the_memory_budget_returns_after_refused_and_abandoned_bodies() {
    let budget = 2 * wire::MAX_RESPONSE_FRAME as usize + (1 << 20);
    let (_d, engine, server) = start(|c| {
        c.memory_budget = budget;
        c.max_connections = 64;
    });
    engine.put("row", "1").unwrap();
    let big = put("big", &"v".repeat(900 << 10)).encode(1);
    // sequential: half a body, then gone
    for _ in 0..30 {
        let mut c = Client::connect(&server);
        let _ = c.s.write_all(&big[..big.len() / 2]);
    }
    // concurrent: ten 900 KiB bodies held open at once; the budget (5 MiB)
    // can't hold them all, so some are told BUSY before their body is read
    let mut held: Vec<Client> = (0..10).map(|_| Client::connect(&server)).collect();
    for c in &mut held {
        // a refused body is never read: the server closes and the write fails
        let _ = c.s.write_all(&big[..big.len() - 10]);
    }
    std::thread::sleep(Duration::from_millis(200));
    let mut busy = 0;
    for c in &mut held {
        let _ = c.s.set_read_timeout(Some(Duration::from_millis(50)));
        match c.recv() {
            Ok((_, r)) => {
                assert_eq!(code(r), ErrorCode::BUSY);
                busy += 1;
            }
            Err(e) if refused_unread(&e) => busy += 1,
            Err(_) => {}
        }
    }
    assert!(busy >= 5, "only {busy} of 10 told BUSY with a 5 MiB budget");
    drop(held);
    // and many that connect and leave at once
    for _ in 0..50 {
        drop(Client::raw(&server));
    }
    wait_until("connections to close", || server.connections() == 0);
    // a SCAN needs 4 MiB of budget: it works only if every byte came back
    let mut c = Client::connect(&server);
    assert_eq!(
        c.call(&scan(None, None, 10)),
        Response::Rows {
            rows: vec![("row".into(), "1".into())],
            next: None
        }
    );
    assert_eq!(engine.get("big").unwrap(), None);
}

#[test]
fn a_client_that_closes_mid_body_leaves_nothing_behind() {
    let (_d, engine, server) = start(|_| {});
    for cut in [5, 11, 20, 500] {
        let mut c = Client::connect(&server);
        let f = put("midbody", &"v".repeat(1000)).encode(1);
        c.s.write_all(&f[..cut]).unwrap();
    }
    wait_until("connections to close", || server.connections() == 0);
    assert_eq!(engine.get("midbody").unwrap(), None);
}

// ---------------------------------------------------------------- garbage

#[test]
fn garbage_from_many_clients_never_takes_the_server_down() {
    let (_d, engine, server) = start(quick);
    let addr = server.local_addr();
    let threads: Vec<_> = (0..48u64)
        .map(|t| {
            std::thread::spawn(move || {
                let mut seed = 0xC0FFEE ^ (t * 7919);
                let mut c = Client::raw_at(addr).unwrap();
                c.s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                match t % 3 {
                    // pure garbage, no handshake
                    0 => {
                        let n = (splitmix(&mut seed) % 8192) as usize + 1;
                        let bytes: Vec<u8> = (0..n).map(|_| splitmix(&mut seed) as u8).collect();
                        let _ = c.s.write_all(&bytes);
                        assert!(c.closed());
                    }
                    // well-framed random requests: every one is answered, in order
                    1 => {
                        assert!(matches!(c.call(&hello(1, 1)), Response::Welcome { .. }));
                        let mut buf = Vec::new();
                        let mut ids = Vec::new();
                        for _ in 0..200 {
                            let r = splitmix(&mut seed);
                            let k = r as u8;
                            let flags = if r >> 8 & 7 == 0 { (r >> 16) as u8 } else { 0 };
                            let blen = (r >> 24) as usize % 48;
                            let body: Vec<u8> =
                                (0..blen).map(|_| splitmix(&mut seed) as u8).collect();
                            let id = (r >> 32) as u32;
                            buf.extend(raw(k, flags, id, &body));
                            ids.push(id);
                        }
                        c.s.write_all(&buf).unwrap();
                        for id in ids {
                            let (got, _) = c.recv().expect("an answer for every framed request");
                            assert_eq!(got, id);
                        }
                    }
                    // handshake, then garbage on the frame stream
                    _ => {
                        assert!(matches!(c.call(&hello(1, 1)), Response::Welcome { .. }));
                        let n = (splitmix(&mut seed) % 4096) as usize + 1;
                        let bytes: Vec<u8> = (0..n).map(|_| splitmix(&mut seed) as u8).collect();
                        let _ = c.s.write_all(&bytes);
                        assert!(c.closed());
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let mut c = Client::connect(&server);
    assert_eq!(c.call(&put("after-garbage", "ok")), Response::Ok);
    assert_eq!(
        c.call(&get("after-garbage")),
        Response::Value(Some("ok".into()))
    );
    assert!(matches!(
        c.call(&scan(None, None, 1000)),
        Response::Rows { .. }
    ));
    drop(c);
    wait_until("connections to close", || server.connections() == 0);
    assert_eq!(engine.get("after-garbage").unwrap().as_deref(), Some("ok"));
}

// ---------------------------------------------------------------- durability

#[test]
fn acked_writes_survive_dropping_the_server_and_reopening() {
    let dir = TestDir::new();
    let engine = Engine::open(dir.path()).unwrap();
    let server = Server::start(engine.clone(), &std_env(), cfg(|_| {})).unwrap();
    let addr = server.local_addr();
    let writers: Vec<_> = (0..4)
        .map(|t| {
            std::thread::spawn(move || {
                let mut c = Client::raw_at(addr).unwrap();
                assert!(matches!(c.call(&hello(1, 1)), Response::Welcome { .. }));
                for i in 0..250 {
                    assert_eq!(
                        c.call(&put(&format!("d{t}-{i:03}"), &format!("{t}.{i}"))),
                        Response::Ok
                    );
                    if i % 5 == 0 {
                        assert_eq!(
                            c.call(&Request::Delete {
                                key: format!("d{t}-{i:03}")
                            }),
                            Response::Ok
                        );
                    }
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    drop(server);
    drop(engine);
    let engine = Engine::open(dir.path()).unwrap();
    for t in 0..4 {
        for i in 0..250 {
            let want = (i % 5 != 0).then(|| format!("{t}.{i}"));
            assert_eq!(
                engine.get(&format!("d{t}-{i:03}")).unwrap(),
                want,
                "d{t}-{i:03}"
            );
        }
    }
}

// An Env over MemEnv whose fsyncs fail while `fail` is set.
struct FailEnv {
    inner: MemEnv,
    fail: Arc<AtomicBool>,
}

struct FailFile {
    inner: Box<dyn EnvFile>,
    fail: Arc<AtomicBool>,
}

impl Read for FailFile {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.inner.read(b)
    }
}
impl Write for FailFile {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.inner.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
impl Seek for FailFile {
    fn seek(&mut self, p: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(p)
    }
}
impl EnvFile for FailFile {
    fn sync_all(&self) -> io::Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(io::Error::other("injected fsync failure"));
        }
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
}

impl FailEnv {
    fn wrap(&self, f: io::Result<Box<dyn EnvFile>>) -> io::Result<Box<dyn EnvFile>> {
        Ok(Box::new(FailFile {
            inner: f?,
            fail: self.fail.clone(),
        }))
    }
}

impl Env for FailEnv {
    fn open_read(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.inner.open_read(p)
    }
    fn open_rw(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.wrap(self.inner.open_rw(p))
    }
    fn open_append(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.wrap(self.inner.open_append(p))
    }
    fn create_truncate(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.wrap(self.inner.create_truncate(p))
    }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.inner.rename(a, b)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.inner.remove_file(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_dir(p)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.inner.create_dir_all(p)
    }
    fn exists(&self, p: &Path) -> bool {
        self.inner.exists(p)
    }
    fn is_plain_file(&self, path: &Path) -> io::Result<bool> {
        self.inner.is_plain_file(path)
    }
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.inner.real_path(path)
    }
    fn sync_dir(&self, p: &Path) -> io::Result<()> {
        self.inner.sync_dir(p)
    }
    fn lock_file(&self, p: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.inner.lock_file(p)
    }
    fn now(&self) -> Duration {
        self.inner.now()
    }

    fn logger(&self) -> &Logger {
        self.inner.logger()
    }
    fn next_u64(&self) -> u64 {
        self.inner.next_u64()
    }
    fn spawn(&self, name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
        self.inner.spawn(name, body)
    }
    fn sleep(&self, d: Duration) {
        self.inner.sleep(d)
    }
    fn listen(
        &self,
        addr: std::net::SocketAddr,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvListener>> {
        self.inner.listen(addr)
    }
    fn connect(
        &self,
        addr: std::net::SocketAddr,
        timeout: Duration,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvStream>> {
        self.inner.connect(addr, timeout)
    }
    fn fill_secure_random(&self, buf: &mut [u8]) -> std::io::Result<()> {
        self.inner.fill_secure_random(buf)
    }
    fn create_private(
        &self,
        path: &std::path::Path,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvFile>> {
        self.inner.create_private(path)
    }
    fn is_private(&self, path: &std::path::Path) -> std::io::Result<bool> {
        self.inner.is_private(path)
    }
}

#[test]
fn engine_errors_are_answered_engine_and_keep_the_connection() {
    let fail = Arc::new(AtomicBool::new(false));
    let fenv: EnvRef = Arc::new(FailEnv {
        inner: MemEnv::new(7),
        fail: fail.clone(),
    });
    let engine = Engine::open_with_env(&fenv, "/db").unwrap();
    let server = Server::start(engine.clone(), &std_env(), cfg(|_| {})).unwrap();
    let mut c = Client::connect(&server);
    assert_eq!(c.call(&put("good", "1")), Response::Ok);
    fail.store(true, Ordering::SeqCst);
    let id = c.send(&put("bad", "2"));
    let (got, r) = c.recv().unwrap();
    assert_eq!(got, id);
    match r {
        Response::Error { code, message } => {
            assert_eq!(code, ErrorCode::ENGINE);
            assert!(!message.is_empty());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        code(c.call(&Request::Delete { key: "good".into() })),
        ErrorCode::ENGINE
    );
    // the connection is still open and reads still work
    assert_eq!(c.call(&Request::Ping), Response::Pong);
    assert_eq!(c.call(&get("good")), Response::Value(Some("1".into())));
    drop(server);
}

#[test]
fn a_scan_page_blocked_on_a_slow_reader_stays_charged_to_the_budget() {
    // protocol.md: the budget covers "request bodies and SCAN pages, all
    // connections together". A page waiting on a full socket is still in
    // memory (the rows plus the encoded frame), so with room for one page a
    // second SCAN must be told BUSY until the first is written.
    let (_d, engine, server) = start(|c| {
        c.memory_budget = 2 * wire::MAX_RESPONSE_FRAME as usize + (1 << 20);
        c.write_timeout = Duration::from_secs(30);
    });
    let value = "v".repeat(32 << 10);
    for i in 0..1_000 {
        engine.put(&format!("k{i:04}"), &value).unwrap();
    }
    let mut stuck = Client::connect(&server);
    for _ in 0..4 {
        stuck.send(&scan(None, None, 1000));
    }
    std::thread::sleep(Duration::from_millis(500));
    let mut c = Client::connect(&server);
    match c.call(&scan(None, None, 1000)) {
        Response::Error { code, .. } => assert_eq!(code, ErrorCode::BUSY),
        Response::Rows { rows, .. } => panic!(
            "second SCAN got {} rows while the first page still waits on its socket",
            rows.len()
        ),
        other => panic!("{other:?}"),
    }
}
