//! Security tests for the TCP server (#19): crashes, desync, slowloris,
//! lockout, bind safety. Loopback only, port 0.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use youdaheDB::env::std_env;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{
    self, kind, ErrorCode, Request, Response, HEADER_LEN, MAX_FRAME, MAX_HELLO_FRAME,
};
use youdaheDB::Engine;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ydb-sec-server-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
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

fn start(tweak: impl FnOnce(&mut ServerConfig)) -> (TestDir, Engine, Server) {
    let dir = TestDir::new();
    let engine = Engine::open(dir.0.to_str().unwrap()).unwrap();
    let mut cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    tweak(&mut cfg);
    let server = Server::start(engine.clone(), &std_env(), cfg).unwrap();
    (dir, engine, server)
}

fn raw(server: &Server) -> TcpStream {
    let s = TcpStream::connect_timeout(&server.local_addr(), Duration::from_secs(2)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s
}

fn frame(kind: u8, flags: u8, id: u32, body: &[u8]) -> Vec<u8> {
    let mut f = ((body.len() + HEADER_LEN) as u32).to_le_bytes().to_vec();
    f.push(kind);
    f.push(flags);
    f.extend(id.to_le_bytes());
    f.extend(body);
    f
}

fn hello(min: u16, max: u16, mech: &str) -> Vec<u8> {
    Request::Hello {
        min_version: min,
        max_version: max,
        capabilities: 0,
        mechanism: mech.into(),
    }
    .encode(0)
}

fn recv(s: &mut TcpStream) -> io::Result<(u32, Response)> {
    // u32::MAX: see what the server actually sends, not what a client accepts
    let f = wire::read_frame(s, u32::MAX)?;
    Ok((f.id, Response::decode(f.kind, &f.body)?))
}

fn connect(server: &Server) -> TcpStream {
    let mut s = raw(server);
    s.write_all(&hello(1, 1, "NONE")).unwrap();
    assert!(matches!(recv(&mut s).unwrap().1, Response::Welcome { .. }));
    s
}

fn code(r: Response) -> ErrorCode {
    match r {
        Response::Error { code, .. } => code,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn closed(s: &mut TcpStream) -> bool {
    let mut b = [0u8; 4096];
    loop {
        match s.read(&mut b) {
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

fn scan(start: Option<&str>, end: Option<&str>, limit: u32) -> Request {
    Request::Scan {
        start: start.map(str::to_string),
        end: end.map(str::to_string),
        limit,
    }
}

fn wait_until(what: &str, within: Duration, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < within, "{what} not within {within:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn frame_length_edges_never_crash_or_desync() {
    let (_d, _e, server) = start(|_| {});
    let mut c = connect(&server);
    // len exactly 6: a PING is fine, a GET with no body is a bad request
    c.write_all(&frame(kind::PING, 0, 1, &[])).unwrap();
    assert_eq!(recv(&mut c).unwrap(), (1, Response::Pong));
    c.write_all(&frame(kind::GET, 0, 2, &[])).unwrap();
    assert_eq!(code(recv(&mut c).unwrap().1), ErrorCode::BAD_REQUEST);
    // len exactly MAX_FRAME, unknown kind: read in full, answered, still open
    let body = vec![0xAB; MAX_FRAME as usize - HEADER_LEN];
    c.write_all(&frame(0x42, 0, 3, &body)).unwrap();
    assert_eq!(code(recv(&mut c).unwrap().1), ErrorCode::BAD_REQUEST);
    c.write_all(&frame(kind::PING, 0, 4, &[])).unwrap();
    assert_eq!(recv(&mut c).unwrap(), (4, Response::Pong));
    // MAX_FRAME + 1, u32::MAX, 5 and 0: refused and closed
    for (len, want) in [
        (MAX_FRAME + 1, ErrorCode::TOO_LARGE),
        (u32::MAX, ErrorCode::TOO_LARGE),
        (5, ErrorCode::BAD_FRAME),
        (0, ErrorCode::BAD_FRAME),
    ] {
        let mut c = connect(&server);
        c.write_all(&len.to_le_bytes()).unwrap();
        assert_eq!(code(recv(&mut c).unwrap().1), want, "len {len}");
        assert!(closed(&mut c));
    }
    let mut c = connect(&server);
    c.write_all(&frame(kind::PING, 0, 9, &[])).unwrap();
    assert_eq!(recv(&mut c).unwrap(), (9, Response::Pong));
}

#[test]
fn hello_edge_cases_never_crash() {
    let (_d, _e, server) = start(|_| {});
    for (min, max) in [(1, 0), (2, 1), (0, 0), (u16::MAX, 0), (4, u16::MAX)] {
        let mut c = raw(&server);
        c.write_all(&hello(min, max, "NONE")).unwrap();
        let r = recv(&mut c).unwrap().1;
        assert_eq!(code(r), ErrorCode::UNSUPPORTED_VERSION, "{min}..{max}");
        assert!(closed(&mut c));
    }
    let mut c = raw(&server);
    c.write_all(&hello(0, u16::MAX, "NONE")).unwrap();
    assert!(matches!(
        recv(&mut c).unwrap().1,
        Response::Welcome { version: 3, .. }
    ));
    // a Hello of exactly MAX_HELLO_FRAME, mechanism of control chars that
    // Debug-escapes to ~6x its size
    let pad = MAX_HELLO_FRAME as usize - HEADER_LEN - 4 - 2 - 2 - 4 - 4;
    let mut c = raw(&server);
    let f = hello(1, 1, &"\u{1}".repeat(pad));
    assert_eq!(f.len() - 4, MAX_HELLO_FRAME as usize);
    c.write_all(&f).unwrap();
    assert_eq!(code(recv(&mut c).unwrap().1), ErrorCode::AUTH_FAILED);
    assert!(closed(&mut c));
    // one byte longer: too large
    let mut c = raw(&server);
    c.write_all(&hello(1, 1, &"x".repeat(pad + 1))).unwrap();
    assert_eq!(code(recv(&mut c).unwrap().1), ErrorCode::TOO_LARGE);
    // invalid UTF-8 mechanism, bad magic, empty body, wrong kind first
    let mut bad = b"YDB\0\x01\x00\x01\x00\0\0\0\0\x02\0\0\0".to_vec();
    bad.extend([0xC3, 0x28]);
    for f in [
        frame(kind::HELLO, 0, 1, &bad),
        frame(kind::HELLO, 0, 1, b"XDB\0"),
        frame(kind::HELLO, 0, 1, &[]),
        frame(kind::PING, 0, 1, &[]),
    ] {
        let mut c = raw(&server);
        c.write_all(&f).unwrap();
        assert!(matches!(recv(&mut c).unwrap().1, Response::Error { .. }));
        assert!(closed(&mut c));
    }
    // the server survived all of it
    let mut c = connect(&server);
    c.write_all(&frame(kind::PING, 0, 2, &[])).unwrap();
    assert_eq!(recv(&mut c).unwrap(), (2, Response::Pong));
}

// "A request with any flag set is answered BAD_REQUEST" - but not a Hello
#[test]
fn hello_with_flags_is_refused() {
    let (_d, _e, server) = start(|_| {});
    let mut c = raw(&server);
    c.write_all(&frame(kind::HELLO, 0xFF, 1, &hello(1, 1, "NONE")[10..]))
        .unwrap();
    let r = recv(&mut c).unwrap().1;
    assert!(
        matches!(r, Response::Error { .. }),
        "flags 0xff Hello got {r:?}"
    );
}

#[test]
fn malformed_bodies_do_not_smuggle_pipelined_requests() {
    let (_d, engine, server) = start(|_| {});
    let mut c = connect(&server);
    let put = |k: &str, v: &str, id| {
        Request::Put {
            key: k.into(),
            value: v.into(),
        }
        .encode(id)
    };
    let smuggled = put("smug2", "x", 99);
    let mut lying = vec![0xFF, 0xFF, 0xFF, 0x7F];
    lying.extend(&put("smug4", "x", 98));
    let big_key = put(&"k".repeat(wire::MAX_KEY_LEN + 1), "x", 0);
    let mut all = Vec::new();
    all.extend(frame(kind::PUT, 1, 10, &put("smug1", "x", 0)[10..]));
    all.extend(frame(kind::GET, 0, 11, &lying));
    all.extend(frame(kind::SCAN, 0, 12, &[2, 0, 1, 0, 0, 0]));
    all.extend(frame(0x42, 0, 13, &smuggled));
    all.extend(frame(kind::PUT, 0, 14, &big_key[10..]));
    all.extend(frame(kind::SCAN, 0, 15, &[0, 0, 0, 0, 0, 0]));
    all.extend(frame(kind::HELLO, 0, 16, &hello(1, 1, "NONE")[10..]));
    all.extend(frame(kind::AUTH, 0, 17, &smuggled));
    all.extend(frame(kind::STARTTLS, 0, 18, &smuggled));
    all.extend(frame(kind::PONG, 0, 19, &smuggled));
    all.extend(scan(None, None, u32::MAX).encode(20));
    all.extend(frame(kind::PING, 0, 21, &[]));
    c.write_all(&all).unwrap();
    for id in 10..=19 {
        let (got, r) = recv(&mut c).unwrap();
        assert_eq!(got, id);
        assert!(matches!(r, Response::Error { .. }), "id {id}: {r:?}");
    }
    assert_eq!(
        recv(&mut c).unwrap(),
        (
            20,
            Response::Rows {
                rows: vec![],
                next: None
            }
        )
    );
    assert_eq!(recv(&mut c).unwrap(), (21, Response::Pong));
    for k in ["smug1", "smug2", "smug3", "smug4"] {
        assert_eq!(engine.get(k).unwrap(), None, "{k} was smuggled");
    }
}

#[test]
fn reversed_equal_and_multibyte_scan_bounds() {
    let (_d, engine, server) = start(|_| {});
    for k in ["a", "b", "é", "日本", "日本語"] {
        engine.put(k, "v").unwrap();
    }
    let mut c = connect(&server);
    let empty = Response::Rows {
        rows: vec![],
        next: None,
    };
    for (s, e) in [("b", "a"), ("b", "b"), ("日本語", "é"), ("\u{10FFFF}", "")] {
        c.write_all(&scan(Some(s), Some(e), 5).encode(1)).unwrap();
        assert_eq!(recv(&mut c).unwrap().1, empty, "{s:?}..{e:?}");
    }
    c.write_all(&scan(Some("日本"), Some("日本\0"), 5).encode(2))
        .unwrap();
    match recv(&mut c).unwrap().1 {
        Response::Rows { rows, next: None } => assert_eq!(rows.len(), 1),
        other => panic!("{other:?}"),
    }
}

// The doc says a page "always holds at least one row ... so a larger one
// still fits in MAX_FRAME". A row just under 4 MiB followed by a 4 MiB row
// makes one ~8 MiB page that a client reading with MAX_FRAME refuses.
#[test]
fn a_scan_page_fits_in_max_frame() {
    let (_d, engine, server) = start(|_| {});
    engine
        .put("a", &"x".repeat(wire::MAX_SCAN_BYTES - 2))
        .unwrap();
    engine.put("b", &"y".repeat(wire::MAX_VALUE_LEN)).unwrap();
    let mut c = connect(&server);
    c.write_all(&scan(None, None, 1000).encode(1)).unwrap();
    let mut len = [0u8; 4];
    c.read_exact(&mut len).unwrap();
    let len = u32::from_le_bytes(len);
    assert!(
        len <= wire::MAX_RESPONSE_FRAME,
        "ROWS frame of {len} bytes is over MAX_RESPONSE_FRAME: clients can never read this range"
    );
}

// A SCAN reserves 4 MiB, but the reservation is dropped when execute()
// returns, before the page is encoded and written. A client that never
// reads keeps its page (and the encoded copy) alive outside the budget.
#[test]
fn a_scan_page_stays_reserved_until_written() {
    let (_d, engine, server) =
        start(|cfg| cfg.memory_budget = 2 * wire::MAX_RESPONSE_FRAME as usize + (1 << 20));
    let v = "v".repeat(8 << 10);
    for i in 0..1000 {
        engine.put(&format!("k{i:04}"), &v).unwrap();
    }
    let mut stuck = connect(&server);
    stuck.write_all(&scan(None, None, 1000).encode(1)).unwrap();
    // the server builds a ~4 MiB page and blocks writing it
    std::thread::sleep(Duration::from_millis(500));
    let mut other = connect(&server);
    other.write_all(&scan(None, None, 1000).encode(2)).unwrap();
    let r = recv(&mut other).unwrap().1;
    assert!(
        matches!(&r, Response::Error { code, .. } if *code == ErrorCode::BUSY),
        "second 4 MiB page served while the first is still held: budget allows one"
    );
    drop(stuck);
}

#[test]
fn a_slow_reader_is_cut_off_by_the_absolute_write_deadline() {
    let (_d, engine, server) = start(|cfg| cfg.write_timeout = Duration::from_millis(800));
    let v = "v".repeat(8 << 10);
    for i in 0..1000 {
        engine.put(&format!("k{i:04}"), &v).unwrap();
    }
    let mut c = connect(&server);
    c.write_all(&scan(None, None, 1000).encode(1)).unwrap();
    assert_eq!(server.connections(), 1);
    // read a little, steadily: never idle, never fast enough
    let t = Instant::now();
    let mut b = [0u8; 64];
    while server.connections() > 0 {
        assert!(
            t.elapsed() < Duration::from_secs(4),
            "write deadline not absolute"
        );
        let _ = c.read(&mut b);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn silent_sockets_are_freed_by_the_handshake_timeout() {
    let (_d, _e, server) = start(|cfg| {
        cfg.max_connections = 4;
        cfg.handshake_timeout = Duration::from_millis(400);
    });
    let silent: Vec<TcpStream> = (0..4).map(|_| raw(&server)).collect();
    wait_until("4 open", Duration::from_secs(2), || {
        server.connections() == 4
    });
    let mut c = raw(&server);
    assert_eq!(code(recv(&mut c).unwrap().1), ErrorCode::BUSY);
    // half-open inside a frame too: 3 length bytes, then nothing
    wait_until("slots freed", Duration::from_secs(3), || {
        server.connections() == 0
    });
    let mut half = raw(&server);
    half.write_all(&[10, 0, 0]).unwrap();
    assert!(closed(&mut half));
    let mut c = connect(&server);
    c.write_all(&frame(kind::PING, 0, 1, &[])).unwrap();
    assert_eq!(recv(&mut c).unwrap(), (1, Response::Pong));
    drop(silent);
}

// No auth: a client that completes Hello and pings inside idle_timeout
// holds its slot forever. By design for v1; documents the lockout.
#[test]
fn info_handshaken_pingers_hold_every_slot() {
    let (_d, _e, server) = start(|cfg| {
        cfg.max_connections = 2;
        cfg.idle_timeout = Duration::from_millis(400);
    });
    let mut hogs: Vec<TcpStream> = (0..2).map(|_| connect(&server)).collect();
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(1500) {
        for h in &mut hogs {
            h.write_all(&frame(kind::PING, 0, 1, &[])).unwrap();
            assert_eq!(recv(h).unwrap().1, Response::Pong);
        }
        let mut legit = raw(&server);
        assert_eq!(code(recv(&mut legit).unwrap().1), ErrorCode::BUSY);
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[test]
fn shutdown_returns_while_a_client_never_reads() {
    let (_d, engine, server) = start(|_| {});
    let v = "v".repeat(8 << 10);
    for i in 0..1000 {
        engine.put(&format!("k{i:04}"), &v).unwrap();
    }
    let mut stuck = connect(&server);
    for id in 0..4 {
        stuck.write_all(&scan(None, None, 1000).encode(id)).unwrap();
    }
    let mut half = raw(&server);
    half.write_all(&[200, 0]).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let t = Instant::now();
    server.shutdown();
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert_eq!(server.connections(), 0);
}

#[test]
fn bind_safety() {
    let dir = TestDir::new();
    let engine = Engine::open(dir.0.to_str().unwrap()).unwrap();
    let try_bind = |addr: &str, allow: bool| {
        let cfg = ServerConfig {
            listen: addr.parse().unwrap(),
            allow_plaintext_remote: allow,
            ..ServerConfig::default()
        };
        Server::start(engine.clone(), &std_env(), cfg)
    };
    for a in ["0.0.0.0:0", "[::]:0", "192.0.2.1:0", "[::ffff:192.0.2.1]:0"] {
        let e = try_bind(a, false).err().expect(a);
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{a}");
    }
    // loopback, including the rest of 127/8 (may not be configured locally)
    for a in ["127.0.0.1:0", "[::1]:0", "127.1.2.3:0"] {
        match try_bind(a, false) {
            Ok(s) => drop(s),
            Err(e) => assert_ne!(e.kind(), io::ErrorKind::InvalidInput, "{a}: {e}"),
        }
    }
    // unspecified with allow_plaintext_remote: shutdown wakes accept and returns
    for a in ["0.0.0.0:0", "[::]:0"] {
        let s = try_bind(a, true).unwrap();
        let t = Instant::now();
        drop(s);
        assert!(t.elapsed() < Duration::from_secs(3), "{a}");
    }
}

// ::ffff:127.0.0.1 is loopback, but Ipv6Addr::is_loopback says no
#[test]
fn v4_mapped_loopback_is_accepted() {
    let dir = TestDir::new();
    let engine = Engine::open(dir.0.to_str().unwrap()).unwrap();
    let cfg = ServerConfig {
        listen: "[::ffff:127.0.0.1]:0".parse().unwrap(),
        ..ServerConfig::default()
    };
    match Server::start(engine, &std_env(), cfg) {
        Ok(s) => drop(s),
        Err(e) => assert_ne!(e.kind(), io::ErrorKind::InvalidInput, "{e}"),
    }
}
