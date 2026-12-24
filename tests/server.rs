//! The TCP server (#19) over real loopback sockets.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use youdaheDB::env::{std_env, EnvRef, EnvStream};
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{self, kind, ErrorCode, Request, Response, MAX_FRAME, MAX_RESPONSE_FRAME};
use youdaheDB::Engine;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "youdahedb-server-{}-{}",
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

fn env() -> EnvRef {
    std_env()
}

fn loopback() -> ServerConfig {
    ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    }
}

// a server on a free port, with `tweak` applied to the config
fn start(tweak: impl FnOnce(&mut ServerConfig)) -> (TestDir, Engine, Server) {
    let dir = TestDir::new();
    let engine = Engine::open(dir.0.to_str().unwrap()).unwrap();
    let mut cfg = loopback();
    tweak(&mut cfg);
    let server = Server::start(engine.clone(), &env(), cfg).unwrap();
    (dir, engine, server)
}

struct Client {
    stream: Box<dyn EnvStream>,
    next_id: u32,
}

impl Client {
    fn raw(server: &Server) -> Client {
        let stream = env()
            .connect(server.local_addr(), Duration::from_secs(2))
            .unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Client { stream, next_id: 1 }
    }

    fn connect(server: &Server) -> Client {
        let mut c = Client::raw(server);
        let hello = c.call(&hello(1, 1, "NONE"));
        assert_eq!(
            hello,
            Response::Welcome {
                version: 1,
                capabilities: 0
            }
        );
        c
    }

    fn send(&mut self, req: &Request) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.stream.write_all(&req.encode(id)).unwrap();
        id
    }

    fn recv(&mut self) -> io::Result<(u32, Response)> {
        let f = wire::read_frame(&mut self.stream, MAX_RESPONSE_FRAME)?;
        Ok((f.id, Response::decode(f.kind, &f.body)?))
    }

    fn call(&mut self, req: &Request) -> Response {
        let id = self.send(req);
        let (got, resp) = self.recv().unwrap();
        assert_eq!(got, id, "response id");
        resp
    }

    // the server closed: the next read ends (after an optional error frame)
    fn closed(&mut self) -> bool {
        let mut buf = [0u8; 1];
        loop {
            match self.stream.read(&mut buf) {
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

fn hello(min: u16, max: u16, mechanism: &str) -> Request {
    Request::Hello {
        min_version: min,
        max_version: max,
        capabilities: 0,
        mechanism: mechanism.into(),
    }
}

fn code(resp: Response) -> ErrorCode {
    match resp {
        Response::Error { code, .. } => code,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn put(key: &str, value: &str) -> Request {
    Request::Put {
        key: key.into(),
        value: value.into(),
    }
}

fn get(key: &str) -> Request {
    Request::Get { key: key.into() }
}

#[test]
fn ping_put_get_delete() {
    let (_dir, engine, server) = start(|_| {});
    let mut c = Client::connect(&server);
    assert_eq!(c.call(&Request::Ping), Response::Pong);
    assert_eq!(c.call(&get("k")), Response::Value(None));
    assert_eq!(c.call(&put("k", "v é")), Response::Ok);
    assert_eq!(c.call(&get("k")), Response::Value(Some("v é".into())));
    assert_eq!(engine.get("k").unwrap().as_deref(), Some("v é"));
    assert_eq!(c.call(&put("", "")), Response::Ok);
    assert_eq!(c.call(&get("")), Response::Value(Some("".into())));
    assert_eq!(c.call(&Request::Delete { key: "k".into() }), Response::Ok);
    assert_eq!(c.call(&get("k")), Response::Value(None));
}

#[test]
fn requests_pipelined_on_one_connection_are_answered_in_order() {
    let (_dir, _engine, server) = start(|_| {});
    let mut c = Client::connect(&server);
    let ids: Vec<u32> = (0..50)
        .map(|i| c.send(&put(&format!("k{i}"), "v")))
        .collect();
    for id in ids {
        assert_eq!(c.recv().unwrap(), (id, Response::Ok));
    }
}

fn scan(start: Option<&str>, end: Option<&str>, limit: u32) -> Request {
    Request::Scan {
        start: start.map(str::to_string),
        end: end.map(str::to_string),
        limit,
    }
}

// follows `next` until the last page
fn scan_all(
    c: &mut Client,
    start: Option<&str>,
    end: Option<&str>,
    limit: u32,
) -> (Vec<(String, String)>, usize) {
    let mut all = Vec::new();
    let mut pages = 0;
    let mut from = start.map(str::to_string);
    loop {
        match c.call(&scan(from.as_deref(), end, limit)) {
            Response::Rows { rows, next } => {
                pages += 1;
                assert!(
                    !rows.is_empty() || next.is_none(),
                    "an empty page ends the scan"
                );
                all.extend(rows);
                match next {
                    Some(n) => from = Some(n),
                    None => return (all, pages),
                }
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn a_paged_scan_returns_every_row_once_in_order() {
    let (_dir, engine, server) = start(|_| {});
    for i in 0..2_500 {
        engine.put(&format!("k{i:05}"), &format!("v{i}")).unwrap();
        if i % 700 == 0 {
            engine.flush().unwrap();
        }
    }
    engine.delete("k00010").unwrap();
    let want: Vec<(String, String)> = engine
        .scan()
        .unwrap()
        .iter()
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    let mut c = Client::connect(&server);

    // the server caps a page at 1,000 rows whatever the client asks for
    let (all, pages) = scan_all(&mut c, None, None, u32::MAX);
    assert_eq!((all.len(), pages), (2_499, 3));
    assert_eq!(all, want);
    let (all, pages) = scan_all(&mut c, None, None, 7);
    assert_eq!((all, pages), (want.clone(), 2_499usize.div_ceil(7)));

    let (some, _) = scan_all(&mut c, Some("k01000"), Some("k01100"), 30);
    let expect: Vec<_> = want
        .iter()
        .filter(|(k, _)| k.as_str() >= "k01000" && k.as_str() < "k01100")
        .cloned()
        .collect();
    assert_eq!(some, expect);
    // exactly a page of rows left: `next` is only sent when another row
    // exists, so there is no empty last page
    let (tail, pages) = scan_all(&mut c, Some("k02491"), None, 9);
    assert_eq!((tail.len(), pages), (9, 1));
    let (tail, pages) = scan_all(&mut c, Some("k02490"), None, 9);
    assert_eq!((tail.len(), pages), (10, 2));
}

#[test]
fn a_huge_row_still_makes_a_page_of_one() {
    let (_dir, engine, server) = start(|_| {});
    let big = "x".repeat(wire::MAX_VALUE_LEN);
    for k in ["a", "b", "c"] {
        engine.put(k, &big).unwrap();
    }
    let mut c = Client::connect(&server);
    match c.call(&scan(None, None, 1000)) {
        Response::Rows { rows, next } => {
            // 4 MiB of page budget: the first row fills it
            assert_eq!(rows.len(), 1);
            assert_eq!(next.as_deref(), Some("a\0"));
        }
        other => panic!("{other:?}"),
    }
    let (all, _) = scan_all(&mut c, None, None, 1000);
    assert_eq!(all.len(), 3);
}

#[test]
fn the_handshake_must_come_first_and_agree() {
    let (_dir, _engine, server) = start(|_| {});
    let mut c = Client::raw(&server);
    assert_eq!(code(c.call(&Request::Ping)), ErrorCode::HANDSHAKE_REQUIRED);
    assert!(c.closed());

    let mut c = Client::raw(&server);
    assert_eq!(
        code(c.call(&hello(4, 5, "NONE"))),
        ErrorCode::UNSUPPORTED_VERSION
    );
    assert!(c.closed());

    // a wide range gets the newest version the server speaks (#127)
    let mut c = Client::raw(&server);
    assert!(matches!(
        c.call(&hello(0, 9, "NONE")),
        Response::Welcome { version: 3, .. }
    ));

    let mut c = Client::raw(&server);
    assert_eq!(
        code(c.call(&hello(1, 1, "SCRAM-SHA-256"))),
        ErrorCode::AUTH_FAILED
    );
    assert!(c.closed());

    // not our protocol at all
    let mut c = Client::raw(&server);
    c.stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    assert!(c.closed());
}

#[test]
fn a_bad_request_is_answered_and_the_connection_stays_usable() {
    let (_dir, _engine, server) = start(|_| {});
    let mut c = Client::connect(&server);
    let raw = |kind: u8, flags: u8, id: u32, body: &[u8]| {
        let mut f = ((wire::HEADER_LEN + body.len()) as u32)
            .to_le_bytes()
            .to_vec();
        f.push(kind);
        f.push(flags);
        f.extend(id.to_le_bytes());
        f.extend(body);
        f
    };
    let cases: [(Vec<u8>, ErrorCode); 6] = [
        (raw(0x42, 0, 9, b""), ErrorCode::BAD_REQUEST), // unknown kind
        (raw(kind::AUTH, 0, 9, b""), ErrorCode::BAD_REQUEST), // reserved
        (raw(kind::PING, 1, 9, b""), ErrorCode::BAD_REQUEST), // flags
        (
            raw(kind::GET, 0, 9, &[200, 0, 0, 0, b'k']),
            ErrorCode::BAD_REQUEST,
        ), // length past end
        (
            raw(kind::GET, 0, 9, &[2, 0, 0, 0, 0xC3, 0x28]),
            ErrorCode::BAD_REQUEST,
        ), // bad UTF-8
        (raw(kind::HELLO, 0, 9, b""), ErrorCode::BAD_REQUEST), // a second Hello
    ];
    for (frame, want) in cases {
        c.stream.write_all(&frame).unwrap();
        let (id, resp) = c.recv().unwrap();
        assert_eq!((id, code(resp)), (9, want));
        assert_eq!(c.call(&Request::Ping), Response::Pong);
    }
    let long_key = "k".repeat(wire::MAX_KEY_LEN + 1);
    assert_eq!(code(c.call(&get(&long_key))), ErrorCode::TOO_LARGE);
    assert_eq!(c.call(&Request::Ping), Response::Pong);
}

#[test]
fn a_bad_frame_length_closes_the_connection() {
    let (_dir, _engine, server) = start(|_| {});
    let mut c = Client::connect(&server);
    c.stream.write_all(&3u32.to_le_bytes()).unwrap();
    assert_eq!(code(c.recv().unwrap().1), ErrorCode::BAD_FRAME);
    assert!(c.closed());

    let mut c = Client::connect(&server);
    c.stream.write_all(&(MAX_FRAME + 1).to_le_bytes()).unwrap();
    assert_eq!(code(c.recv().unwrap().1), ErrorCode::TOO_LARGE);
    assert!(c.closed());

    // before the handshake the cap is 4 KiB
    let mut c = Client::raw(&server);
    c.stream.write_all(&5000u32.to_le_bytes()).unwrap();
    assert_eq!(code(c.recv().unwrap().1), ErrorCode::TOO_LARGE);
    assert!(c.closed());
}

fn quick(cfg: &mut ServerConfig) {
    cfg.handshake_timeout = Duration::from_millis(400);
    cfg.frame_timeout = Duration::from_millis(400);
    cfg.idle_timeout = Duration::from_millis(400);
}

// sends `bytes` one at a time, `gap` apart, until the server hangs up;
// returns how long that took
fn drip(c: &mut Client, bytes: &[u8], gap: Duration) -> Duration {
    let t = Instant::now();
    for b in bytes {
        if c.stream.write_all(&[*b]).is_err() {
            break;
        }
        std::thread::sleep(gap);
        if t.elapsed() > Duration::from_secs(5) {
            break;
        }
    }
    assert!(c.closed());
    t.elapsed()
}

#[test]
fn a_client_that_trickles_bytes_is_closed_by_the_deadline() {
    let (_dir, _engine, server) = start(quick);
    // the handshake: one byte every 150 ms, each well inside any per-read
    // timeout, but the whole Hello is due 400 ms after connecting
    let mut c = Client::raw(&server);
    let took = drip(
        &mut c,
        &hello(1, 1, "NONE").encode(1),
        Duration::from_millis(150),
    );
    assert!(
        took < Duration::from_millis(1500),
        "handshake drip lasted {took:?}"
    );

    // inside a frame, after the handshake
    let mut c = Client::connect(&server);
    let took = drip(
        &mut c,
        &put("k", &"v".repeat(100)).encode(2),
        Duration::from_millis(150),
    );
    assert!(
        took < Duration::from_millis(1500),
        "frame drip lasted {took:?}"
    );
}

#[test]
fn an_idle_connection_is_closed() {
    let (_dir, _engine, server) = start(quick);
    let mut c = Client::connect(&server);
    let t = Instant::now();
    assert!(c.closed());
    assert!(t.elapsed() < Duration::from_secs(2));
    // a silent client that never says Hello too
    let mut c = Client::raw(&server);
    assert!(c.closed());
}

#[test]
fn connections_over_the_limit_are_told_busy() {
    let (_dir, _engine, server) = start(|cfg| cfg.max_connections = 2);
    let mut a = Client::connect(&server);
    let _b = Client::connect(&server);
    let mut c = Client::raw(&server);
    assert_eq!(code(c.recv().unwrap().1), ErrorCode::BUSY);
    assert!(c.closed());
    // closing one frees its slot
    drop(_b);
    let t = Instant::now();
    loop {
        let mut d = Client::raw(&server);
        d.send(&hello(1, 1, "NONE"));
        if matches!(d.recv().map(|r| r.1), Ok(Response::Welcome { .. })) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "the slot never freed");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(a.call(&Request::Ping), Response::Pong);
}

#[test]
fn bodies_over_the_memory_budget_are_refused_before_they_are_read() {
    let (_dir, _engine, server) = start(|cfg| cfg.memory_budget = 1 << 20);
    let mut c = Client::connect(&server);
    assert_eq!(c.call(&put("small", "v")), Response::Ok);
    // the length says 2 MiB; the server refuses on the header alone
    let frame = put("big", &"v".repeat(2 << 20)).encode(7);
    c.stream.write_all(&frame[..4 + wire::HEADER_LEN]).unwrap();
    assert_eq!(code(c.recv().unwrap().1), ErrorCode::BUSY);
    assert!(c.closed());
    // the budget came back: others still work, and a SCAN is refused, not
    // queued, because its page needs 4 MiB
    let mut d = Client::connect(&server);
    assert_eq!(d.call(&get("small")), Response::Value(Some("v".into())));
    assert_eq!(code(d.call(&scan(None, None, 10))), ErrorCode::BUSY);
    assert_eq!(d.call(&Request::Ping), Response::Pong);
}

#[test]
fn a_client_that_never_reads_its_scan_does_not_block_writers() {
    let (_dir, engine, server) = start(|_| {});
    let value = "v".repeat(32 << 10);
    for i in 0..1_000 {
        engine.put(&format!("k{i:04}"), &value).unwrap();
    }
    // ~32 MiB of pages asked for and never read: the socket buffers fill and
    // the server's write blocks, with no engine lock held
    let mut stuck = Client::connect(&server);
    for _ in 0..8 {
        stuck.send(&scan(None, None, 1000));
    }
    std::thread::sleep(Duration::from_millis(300));
    let mut writer = Client::connect(&server);
    let t = Instant::now();
    for i in 0..100 {
        assert_eq!(writer.call(&put(&format!("w{i}"), "x")), Response::Ok);
    }
    engine.put("direct", "y").unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "writes took {:?}",
        t.elapsed()
    );
}

#[test]
fn shutdown_closes_idle_clients_and_joins_every_thread() {
    let (_dir, engine, server) = start(|_| {});
    let mut clients: Vec<Client> = (0..10).map(|_| Client::connect(&server)).collect();
    assert_eq!(clients[0].call(&put("before", "1")), Response::Ok);
    assert_eq!(server.connections(), 10);
    let t = Instant::now();
    server.shutdown();
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "shutdown took {:?}",
        t.elapsed()
    );
    assert_eq!(server.connections(), 0);
    // idle clients are told why before the connection closes
    for c in &mut clients {
        assert_eq!(code(c.recv().unwrap().1), ErrorCode::SHUTTING_DOWN);
        assert!(c.closed());
    }
    // the engine is still the caller's, and has the write
    assert_eq!(engine.get("before").unwrap().as_deref(), Some("1"));
    server.shutdown(); // twice is fine
    assert!(env()
        .connect(server.local_addr(), Duration::from_millis(500))
        .is_err());
}

#[test]
fn it_refuses_a_non_loopback_address_unless_allowed() {
    let dir = TestDir::new();
    let engine = Engine::open(dir.0.to_str().unwrap()).unwrap();
    let cfg = ServerConfig {
        listen: SocketAddr::from(([0, 0, 0, 0], 0)),
        ..ServerConfig::default()
    };
    let e = Server::start(engine.clone(), &env(), cfg.clone())
        .err()
        .unwrap();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    let server = Server::start(
        engine,
        &env(),
        ServerConfig {
            allow_plaintext_remote: true,
            ..cfg
        },
    )
    .unwrap();
    // shutdown wakes an unspecified-address listener through loopback
    let t = Instant::now();
    drop(server);
    assert!(t.elapsed() < Duration::from_secs(2));
}

#[test]
fn many_clients_writing_at_once_lose_nothing() {
    let (_dir, engine, server) = start(|_| {});
    let addr = server.local_addr();
    let threads: Vec<_> = (0..8)
        .map(|t| {
            std::thread::spawn(move || {
                let stream = env().connect(addr, Duration::from_secs(2)).unwrap();
                let mut c = Client { stream, next_id: 1 };
                assert!(matches!(
                    c.call(&hello(1, 1, "NONE")),
                    Response::Welcome { .. }
                ));
                for i in 0..300 {
                    assert_eq!(
                        c.call(&put(&format!("t{t}-{i:03}"), &format!("{t}:{i}"))),
                        Response::Ok
                    );
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let mut c = Client::connect(&server);
    let (all, _) = scan_all(&mut c, Some("t"), Some("u"), 1000);
    assert_eq!(all.len(), 2_400);
    assert_eq!(engine.get("t7-299").unwrap().as_deref(), Some("7:299"));
}
