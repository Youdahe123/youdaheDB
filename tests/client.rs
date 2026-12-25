//! The Rust client (#20) against a real in-process server, and against
//! fake servers that misbehave in exactly one way each.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use youdaheDB::client::{Client, Error, Options, Pool, Retry};
use youdaheDB::crypto::base64_encode;
use youdaheDB::env::{std_env, EnvRef};
use youdaheDB::scram::MIN_ITERATIONS;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::{self, ErrorCode, Request, Response, MAX_FRAME, MAX_RESPONSE_FRAME};
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> TestDir {
        let p = std::env::temp_dir().join(format!(
            "ydb-client-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TestDir(p)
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

const PASSWORD: &str = "correct horse";

struct Running {
    server: Server,
    _dir: TestDir,
}

impl Running {
    fn addr(&self) -> SocketAddr {
        self.server.local_addr()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.server.shutdown();
    }
}

fn start(users: bool) -> Running {
    let dir = TestDir::new();
    let engine = Engine::open(dir.0.join("db").to_str().unwrap()).unwrap();
    let users = users.then(|| {
        let mut u = UsersFile::new(&env(), MIN_ITERATIONS).unwrap();
        u.set_password(&env(), "alice", PASSWORD).unwrap();
        Arc::new(u)
    });
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        users,
        ..ServerConfig::default()
    };
    Running {
        server: Server::start(engine, &env(), cfg).unwrap(),
        _dir: dir,
    }
}

fn fast() -> Options {
    Options::new().retry(Retry {
        attempts: 3,
        base: Duration::from_millis(1),
        max: Duration::from_millis(5),
    })
}

// ---- fake servers ----

struct Fake {
    addr: SocketAddr,
    accepts: Arc<AtomicUsize>,
}

impl Fake {
    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }
}

/// Runs `handler(connection number, stream)` on its own thread for each
/// connection. The listener lives until the test process ends.
fn fake(handler: impl Fn(usize, TcpStream) + Send + Sync + 'static) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let a = accepts.clone();
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(s) = s else { return };
            let n = a.fetch_add(1, Ordering::SeqCst);
            let h = handler.clone();
            std::thread::spawn(move || h(n, s));
        }
    });
    Fake { addr, accepts }
}

fn read_req(s: &mut TcpStream) -> Option<(u32, Request)> {
    let f = wire::read_frame(s, MAX_FRAME).ok()?;
    Some((f.id, Request::decode(f.kind, &f.body).ok()?))
}

fn send(s: &mut TcpStream, id: u32, r: Response) {
    let _ = s.write_all(&r.encode(id));
}

fn welcome(s: &mut TcpStream) {
    let (id, req) = read_req(s).expect("hello");
    assert!(matches!(req, Request::Hello { .. }), "{req:?}");
    send(
        s,
        id,
        Response::Welcome {
            version: 1,
            capabilities: 0,
        },
    );
}

/// A well-behaved NONE server, for `n` requests (then it hangs up).
fn serve(s: &mut TcpStream, n: usize) {
    welcome(s);
    for _ in 0..n {
        let Some((id, req)) = read_req(s) else { return };
        let r = match req {
            Request::Ping => Response::Pong,
            Request::Get { .. } => Response::Value(None),
            Request::Put { .. } | Request::Delete { .. } => Response::Ok,
            Request::Scan { .. } => Response::Rows {
                rows: vec![],
                next: None,
            },
            other => panic!("{other:?}"),
        };
        send(s, id, r);
    }
}

fn protocol(e: Error) -> String {
    match e {
        Error::Protocol(m) => m,
        other => panic!("expected a protocol error, got {other:?}"),
    }
}

// ---- against the real server ----

#[test]
fn every_operation_round_trips() {
    let srv = start(false);
    let mut c = Client::connect(srv.addr()).unwrap();
    c.ping().unwrap();
    assert_eq!(c.get("missing").unwrap(), None);
    for (k, v) in [("a", "1"), ("b", "2"), ("c", "3"), ("d", "4")] {
        c.put(k, v).unwrap();
    }
    assert_eq!(c.get("b").unwrap().as_deref(), Some("2"));
    c.delete("b").unwrap();
    c.delete("never-there").unwrap();
    assert_eq!(c.get("b").unwrap(), None);
    let keys = |c: &mut Client, rows: Vec<Result<(String, String), Error>>| {
        let _ = c;
        rows.into_iter().map(|r| r.unwrap().0).collect::<Vec<_>>()
    };
    let all: Vec<_> = c.scan(..).collect();
    assert_eq!(keys(&mut c, all), ["a", "c", "d"]);
    let r: Vec<_> = c.scan("b".."d").collect();
    assert_eq!(keys(&mut c, r), ["c"]);
    let r: Vec<_> = c.scan("c"..).collect();
    assert_eq!(keys(&mut c, r), ["c", "d"]);
    let r: Vec<_> = c.scan(.."c").collect();
    assert_eq!(keys(&mut c, r), ["a"]);
    let page = c.scan_page(None, None, 2).unwrap();
    assert_eq!(page.rows.len(), 2);
    assert!(page.next.is_some());
}

#[test]
fn a_scan_walks_every_page() {
    let srv = start(false);
    let mut c = Client::connect(srv.addr()).unwrap();
    // over the server's 1000 rows a page
    for i in 0..2500 {
        c.put(&format!("k{i:05}"), "v").unwrap();
    }
    let rows: Vec<_> = c.scan(..).map(|r| r.unwrap().0).collect();
    assert_eq!(rows.len(), 2500);
    assert!(rows.windows(2).all(|w| w[0] < w[1]));
    // big values force pages smaller than 1000 rows
    let big = "x".repeat(1 << 20);
    for i in 0..9 {
        c.put(&format!("big{i}"), &big).unwrap();
    }
    assert_eq!(c.scan("big".."bih").count(), 9);
}

#[test]
fn a_login_works_and_a_wrong_password_is_auth_failed() {
    let srv = start(true);
    let mut c = Client::connect_with(srv.addr(), Options::new().login("alice", PASSWORD)).unwrap();
    c.put("k", "v").unwrap();
    assert_eq!(c.get("k").unwrap().as_deref(), Some("v"));

    let e = Client::connect_with(srv.addr(), Options::new().login("alice", "wrong")).unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::AUTH_FAILED), "{e:?}");
    assert!(!e.is_transient());
    // NONE against a server with users
    let e = Client::connect(srv.addr()).unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::AUTH_FAILED), "{e:?}");
}

#[test]
fn a_bad_user_name_is_refused_before_connecting() {
    let srv = start(true);
    let e = Client::connect_with(srv.addr(), Options::new().login("a b", PASSWORD)).unwrap_err();
    assert!(matches!(e, Error::InvalidInput(_)), "{e:?}");
}

#[test]
fn oversized_input_is_refused_and_the_connection_kept() {
    let srv = start(false);
    let mut c = Client::connect(srv.addr()).unwrap();
    let big_key = "k".repeat(wire::MAX_KEY_LEN + 1);
    assert!(matches!(c.get(&big_key), Err(Error::InvalidInput(_))));
    assert!(matches!(
        c.put("k", &"v".repeat(wire::MAX_VALUE_LEN + 1)),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        c.scan_page(None, None, 0),
        Err(Error::InvalidInput(_))
    ));
    assert!(c.is_connected());
    c.ping().unwrap();
}

#[test]
fn an_engine_error_keeps_the_connection() {
    let srv = start(false);
    let mut c = Client::connect(srv.addr()).unwrap();
    // an empty key is the engine's to refuse, or not: either way the
    // connection must still work afterwards
    let _ = c.put("", "v");
    assert!(c.is_connected());
    c.ping().unwrap();
}

// ---- fake servers: one fault each ----

#[test]
fn auth_failed_is_not_retried() {
    let f = fake(|_, mut s| {
        // read the pipelined AUTH too: closing with unread bytes resets
        let _hello = read_req(&mut s);
        let _auth = read_req(&mut s);
        send(
            &mut s,
            0,
            Response::Error {
                code: ErrorCode::AUTH_FAILED,
                message: "authentication failed".into(),
            },
        );
    });
    let e = Client::connect_with(f.addr, fast().login("alice", PASSWORD)).unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::AUTH_FAILED));
    assert_eq!(f.accepts(), 1);
}

#[test]
fn busy_on_connect_with_id_0_is_retried() {
    let f = fake(|n, mut s| {
        if n == 0 {
            send(
                &mut s,
                0,
                Response::Error {
                    code: ErrorCode::BUSY,
                    message: "too many connections".into(),
                },
            );
        } else {
            serve(&mut s, 1);
        }
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    c.ping().unwrap();
    assert_eq!(f.accepts(), 2);
}

#[test]
fn busy_on_a_request_drops_the_connection_and_retries() {
    let f = fake(|n, mut s| {
        if n == 0 {
            welcome(&mut s);
            let (id, _) = read_req(&mut s).unwrap();
            send(
                &mut s,
                id,
                Response::Error {
                    code: ErrorCode::BUSY,
                    message: "over the memory budget".into(),
                },
            );
            // the server may or may not close; leave it open, the client
            // must not reuse it anyway
            std::thread::sleep(Duration::from_secs(2));
        } else {
            serve(&mut s, 1);
        }
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    c.put("k", "v").unwrap();
    assert_eq!(f.accepts(), 2);
}

#[test]
fn a_dropped_connection_is_reconnected() {
    let f = fake(|n, mut s| serve(&mut s, if n == 0 { 0 } else { 1 }));
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    c.put("k", "v").unwrap();
    assert_eq!(f.accepts(), 2);
}

#[test]
fn retries_stop_at_the_attempt_count() {
    let f = fake(|_, mut s| serve(&mut s, 0));
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    let e = c.ping().unwrap_err();
    assert!(matches!(e, Error::Network(_)), "{e:?}");
    // 3 tries: on the first connection, then on 2 new ones
    assert_eq!(f.accepts(), 3);
}

#[test]
fn retry_none_tries_once() {
    let f = fake(|_, mut s| serve(&mut s, 0));
    let mut c = Client::connect_with(f.addr, Options::new().retry(Retry::none())).unwrap();
    assert!(c.ping().unwrap_err().is_transient());
    assert_eq!(f.accepts(), 1);
    assert!(!c.is_connected());
}

#[test]
fn a_wrong_server_signature_is_refused() {
    let f = fake(|_, mut s| {
        let _hello = read_req(&mut s).unwrap();
        let (id, Request::Auth { data }) = read_req(&mut s).unwrap() else {
            panic!()
        };
        let cnonce = data.split("r=").nth(1).unwrap().to_string();
        let salt = base64_encode(&[7u8; 16]);
        send(
            &mut s,
            id,
            Response::AuthReply {
                data: format!("r={cnonce}fakeservernonce,s={salt},i=4096"),
            },
        );
        let (id, _final) = read_req(&mut s).unwrap();
        send(
            &mut s,
            id,
            Response::AuthReply {
                data: format!("v={}", base64_encode(&[0u8; 32])),
            },
        );
        std::thread::sleep(Duration::from_secs(2));
    });
    let e = Client::connect_with(f.addr, fast().login("alice", PASSWORD)).unwrap_err();
    assert!(protocol(e).contains("not the real server"));
    assert_eq!(f.accepts(), 1);
}

#[test]
fn a_welcome_without_a_login_is_refused() {
    let f = fake(|_, mut s| {
        welcome(&mut s);
        std::thread::sleep(Duration::from_secs(2));
    });
    let e = Client::connect_with(f.addr, fast().login("alice", PASSWORD)).unwrap_err();
    assert!(protocol(e).contains("skipped authentication"));
}

#[test]
fn too_many_iterations_are_refused_before_any_work() {
    let f = fake(|_, mut s| {
        let _hello = read_req(&mut s).unwrap();
        let (id, Request::Auth { data }) = read_req(&mut s).unwrap() else {
            panic!()
        };
        let cnonce = data.split("r=").nth(1).unwrap().to_string();
        let salt = base64_encode(&[7u8; 16]);
        send(
            &mut s,
            id,
            Response::AuthReply {
                data: format!("r={cnonce}x,s={salt},i=2000000"),
            },
        );
        std::thread::sleep(Duration::from_secs(2));
    });
    let e = Client::connect_with(f.addr, fast().login("alice", PASSWORD)).unwrap_err();
    assert!(protocol(e).contains("iterations"));
}

#[test]
fn an_answer_to_the_wrong_request_is_a_protocol_error() {
    let f = fake(|_, mut s| {
        welcome(&mut s);
        let (id, _) = read_req(&mut s).unwrap();
        send(&mut s, id + 5, Response::Pong);
        std::thread::sleep(Duration::from_secs(2));
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    protocol(c.ping().unwrap_err());
    assert_eq!(f.accepts(), 1, "protocol errors are not retried");
    assert!(!c.is_connected());
}

#[test]
fn the_wrong_kind_of_answer_is_a_protocol_error() {
    let f = fake(|_, mut s| {
        welcome(&mut s);
        let (id, _) = read_req(&mut s).unwrap();
        send(&mut s, id, Response::Pong);
        std::thread::sleep(Duration::from_secs(2));
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    protocol(c.get("k").unwrap_err());
}

#[test]
fn an_oversized_or_garbage_frame_is_a_protocol_error() {
    for len in [MAX_RESPONSE_FRAME + 1, 2] {
        let f = fake(move |_, mut s| {
            welcome(&mut s);
            let _ = read_req(&mut s).unwrap();
            let _ = s.write_all(&len.to_le_bytes());
            std::thread::sleep(Duration::from_secs(2));
        });
        let mut c = Client::connect_with(f.addr, fast()).unwrap();
        protocol(c.ping().unwrap_err());
        assert_eq!(f.accepts(), 1);
    }
}

#[test]
fn a_trickling_server_is_cut_off_at_the_io_timeout() {
    let f = fake(|_, mut s| {
        welcome(&mut s);
        let (id, _) = read_req(&mut s).unwrap();
        for b in Response::Pong.encode(id) {
            if s.write_all(&[b]).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    });
    let opts = Options::new()
        .retry(Retry::none())
        .io_timeout(Duration::from_millis(500));
    let mut c = Client::connect_with(f.addr, opts).unwrap();
    match c.ping().unwrap_err() {
        Error::Network(e) => assert!(
            matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ),
            "{e:?}"
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn nothing_listening_is_a_network_error() {
    let addr = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let e = Client::connect_with(addr, fast()).unwrap_err();
    assert!(matches!(e, Error::Network(_)), "{e:?}");
}

// ---- the pool ----

#[test]
fn the_pool_never_opens_more_than_its_size() {
    let srv = start(false);
    let pool = Pool::new(
        srv.addr(),
        fast().checkout_timeout(Duration::from_millis(100)),
        2,
    )
    .unwrap();
    let a = pool.checkout().unwrap();
    let b = pool.checkout().unwrap();
    assert!(matches!(pool.checkout(), Err(Error::PoolExhausted)));
    assert_eq!(pool.open(), 2);
    drop(a);
    let c = pool.checkout().unwrap();
    assert_eq!(pool.open(), 2);
    drop((b, c));
}

#[test]
fn a_checkout_waits_for_a_connection_to_come_back() {
    let srv = start(false);
    let pool = Pool::new(srv.addr(), fast(), 1).unwrap();
    let held = pool.checkout().unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(held);
    });
    pool.ping().unwrap();
    t.join().unwrap();
    assert_eq!(pool.open(), 1);
}

#[test]
fn a_broken_connection_is_not_returned() {
    let f = fake(|_, mut s| serve(&mut s, 0));
    let pool = Pool::new(f.addr, fast().retry(Retry::none()), 2).unwrap();
    let mut c = pool.checkout().unwrap();
    assert!(c.ping().is_err());
    drop(c);
    assert_eq!(pool.open(), 0);
}

#[test]
fn a_failed_connect_gives_its_slot_back() {
    let addr = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let pool = Pool::new(addr, fast().retry(Retry::none()), 1).unwrap();
    for _ in 0..3 {
        assert!(matches!(pool.checkout(), Err(Error::Network(_))));
        assert_eq!(pool.open(), 0);
    }
}

#[test]
fn a_panic_while_checked_out_closes_the_connection() {
    let srv = start(false);
    let pool = Pool::new(srv.addr(), fast(), 1).unwrap();
    let p = pool.clone();
    let r = std::thread::spawn(move || {
        let _c = p.checkout().unwrap();
        panic!("boom");
    })
    .join();
    assert!(r.is_err());
    assert_eq!(pool.open(), 0);
    pool.ping().unwrap();
}

#[test]
fn an_idle_connection_past_max_idle_is_replaced() {
    let f = fake(|_, mut s| serve(&mut s, 100));
    let pool = Pool::new(f.addr, fast().max_idle(Duration::from_secs(1)), 1).unwrap();
    pool.ping().unwrap();
    pool.ping().unwrap();
    assert_eq!(f.accepts(), 1);
    std::thread::sleep(Duration::from_millis(1500));
    pool.ping().unwrap();
    assert_eq!(f.accepts(), 2);
    assert_eq!(pool.open(), 1);
}

#[test]
fn many_threads_share_a_small_pool_with_logins() {
    let srv = start(true);
    // 3200 synced writes share 4 connections: a slow disk takes a while
    let opts = fast()
        .login("alice", PASSWORD)
        .checkout_timeout(Duration::from_secs(60));
    let pool = Pool::new(srv.addr(), opts, 4).unwrap();
    let threads: Vec<_> = (0..16)
        .map(|t| {
            let pool = pool.clone();
            std::thread::spawn(move || {
                for i in 0..200 {
                    let k = format!("t{t}-{i}");
                    pool.put(&k, "v").unwrap();
                    assert_eq!(pool.get(&k).unwrap().as_deref(), Some("v"));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert!(pool.open() <= 4);
    let mut c = pool.checkout().unwrap();
    assert_eq!(c.scan(..).count(), 16 * 200);
}

#[test]
fn a_login_against_a_server_without_users_is_auth_failed() {
    // the AUTH pipelined with the Hello must not turn the refusal into a
    // reset (closing with unread bytes does that)
    let srv = start(false);
    for _ in 0..100 {
        let e = Client::connect_with(srv.addr(), fast().login("alice", PASSWORD)).unwrap_err();
        assert_eq!(e.code(), Some(ErrorCode::AUTH_FAILED), "{e:?}");
    }
}

#[test]
fn min_iterations_refuses_a_cheap_count() {
    let f = fake(|_, mut s| {
        let _hello = read_req(&mut s).unwrap();
        let (id, Request::Auth { data }) = read_req(&mut s).unwrap() else {
            panic!()
        };
        let cnonce = data.split("r=").nth(1).unwrap().to_string();
        let salt = base64_encode(&[7u8; 16]);
        send(
            &mut s,
            id,
            Response::AuthReply {
                data: format!("r={cnonce}x,s={salt},i=4096"),
            },
        );
        // a proof here would be crackable at 4096 iterations
        assert!(read_req(&mut s).is_none(), "the client sent its proof");
    });
    let opts = fast().login("alice", PASSWORD).min_iterations(100_000);
    let e = Client::connect_with(f.addr, opts).unwrap_err();
    assert!(protocol(e).contains("fewer iterations"));
}

#[test]
fn any_error_with_id_0_drops_the_connection() {
    let f = fake(|n, mut s| {
        if n == 0 {
            welcome(&mut s);
            let _ = read_req(&mut s).unwrap();
            send(
                &mut s,
                0,
                Response::Error {
                    code: ErrorCode::BAD_REQUEST,
                    message: "about the connection".into(),
                },
            );
            std::thread::sleep(Duration::from_secs(2));
        } else {
            serve(&mut s, 1);
        }
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    assert_eq!(c.ping().unwrap_err().code(), Some(ErrorCode::BAD_REQUEST));
    assert!(!c.is_connected());
    c.ping().unwrap();
    assert_eq!(f.accepts(), 2);
}
