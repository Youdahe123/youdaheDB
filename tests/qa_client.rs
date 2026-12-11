//! QA for the Rust client (#20): restarts, SHUTTING_DOWN mid-stream, pool
//! contention with connections dropped in odd states, scans cut short by
//! a server error, edge-size keys and values, request ids, and Debug output.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::Write;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use youdaheDB::client::{Client, Error, Options, Pool, Retry};
use youdaheDB::env::std_env;
use youdaheDB::scram::MIN_ITERATIONS;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::{self, ErrorCode, Request, Response, MAX_FRAME, MAX_KEY_LEN, MAX_VALUE_LEN};
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> TestDir {
        let p = std::env::temp_dir().join(format!(
            "ydb-qa-client-{}-{}",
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

fn start_in(dir: &Path, users: Option<Arc<UsersFile>>) -> Server {
    let engine = Engine::open(dir.join("db").to_str().unwrap()).unwrap();
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        users,
        ..ServerConfig::default()
    };
    Server::start(engine, &std_env(), cfg).unwrap()
}

fn fast() -> Options {
    Options::new().retry(Retry {
        attempts: 3,
        base: Duration::from_millis(1),
        max: Duration::from_millis(5),
    })
}

/// Polls `cond` up to ~20 s (a hang guard, not a timing assertion).
fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..4000 {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("gave up waiting for {what}");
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

fn welcome(s: &mut TcpStream) -> u32 {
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
    id
}

fn answer(req: &Request) -> Response {
    match req {
        Request::Ping => Response::Pong,
        Request::Get { .. } => Response::Value(None),
        Request::Put { .. } | Request::Delete { .. } => Response::Ok,
        Request::Scan { .. } => Response::Rows {
            rows: vec![],
            next: None,
        },
        other => Response::Error {
            code: ErrorCode::BAD_REQUEST,
            message: format!("{other:?}"),
        },
    }
}

fn shutting_down(s: &mut TcpStream, id: u32) {
    send(
        s,
        id,
        Response::Error {
            code: ErrorCode::SHUTTING_DOWN,
            message: "server stopping".into(),
        },
    );
    let _ = s.shutdown(Shutdown::Both);
}

fn rows(r: &[(&str, &str)], next: Option<&str>) -> Response {
    Response::Rows {
        rows: r
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        next: next.map(str::to_string),
    }
}

/// A TCP proxy the test owns: its port never changes, and it forwards to
/// whichever backend is current (or hangs up when there is none), so a
/// "restarted" server can appear at the same address.
struct Proxy {
    addr: SocketAddr,
    backend: Arc<Mutex<Option<SocketAddr>>>,
}

impl Proxy {
    fn new() -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let backend: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
        let b = backend.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { return };
                let Some(to) = *b.lock().unwrap() else {
                    drop(client);
                    continue;
                };
                let Ok(server) = TcpStream::connect(to) else {
                    continue;
                };
                pipe(client.try_clone().unwrap(), server.try_clone().unwrap());
                pipe(server, client);
            }
        });
        Proxy { addr, backend }
    }

    fn point(&self, to: Option<SocketAddr>) {
        *self.backend.lock().unwrap() = to;
    }
}

fn pipe(mut from: TcpStream, mut to: TcpStream) {
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = from.shutdown(Shutdown::Both);
        let _ = to.shutdown(Shutdown::Both);
    });
}

// ---- server restart ----

#[test]
fn a_restart_is_transient_and_the_client_and_pool_recover() {
    let dir = TestDir::new();
    let proxy = Proxy::new();
    let a = start_in(&dir.0, None);
    proxy.point(Some(a.local_addr()));

    let mut c = Client::connect_with(proxy.addr, fast().retry(Retry::none())).unwrap();
    c.put("k", "1").unwrap();
    let pool = Pool::new(proxy.addr, fast(), 3).unwrap();
    {
        // warm all three slots
        let mut held: Vec<_> = (0..3).map(|_| pool.checkout().unwrap()).collect();
        for h in &mut held {
            h.ping().unwrap();
        }
    }
    assert_eq!(pool.open(), 3);

    a.shutdown();
    drop(a);
    proxy.point(None);

    let e = c.put("k", "2").unwrap_err();
    assert!(e.is_transient(), "{e:?}");
    assert!(!c.is_connected());
    let e = pool.put("k", "3").unwrap_err();
    assert!(e.is_transient(), "{e:?}");

    // the same data directory, the same address
    let b = start_in(&dir.0, None);
    proxy.point(Some(b.local_addr()));

    // the acked write survived; the two refused ones were never applied
    assert_eq!(c.get("k").unwrap().as_deref(), Some("1"));
    // stale idle connections are retried onto fresh ones
    for i in 0..6 {
        pool.put("k", &format!("p{i}")).unwrap();
    }
    assert_eq!(pool.get("k").unwrap().as_deref(), Some("p5"));
    assert!(pool.open() <= 3);
    b.shutdown();
}

#[test]
fn every_acked_write_survives_a_restart_under_load() {
    const WORKERS: usize = 6;
    let dir = TestDir::new();
    let proxy = Proxy::new();
    let a = start_in(&dir.0, None);
    proxy.point(Some(a.local_addr()));
    let pool = Pool::new(proxy.addr, fast(), 4).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let acks: Arc<Vec<AtomicUsize>> = Arc::new((0..WORKERS).map(|_| AtomicUsize::new(0)).collect());
    let errs: Arc<Vec<AtomicUsize>> = Arc::new((0..WORKERS).map(|_| AtomicUsize::new(0)).collect());
    let workers: Vec<_> = (0..WORKERS)
        .map(|t| {
            let (pool, stop, acks, errs) = (pool.clone(), stop.clone(), acks.clone(), errs.clone());
            std::thread::spawn(move || {
                let mut acked = Vec::new();
                let mut i = 0usize;
                while !stop.load(Ordering::SeqCst) {
                    let key = format!("w{t}:{i:06}");
                    match pool.put(&key, &i.to_string()) {
                        Ok(()) => {
                            acked.push(key);
                            acks[t].fetch_add(1, Ordering::SeqCst);
                        }
                        Err(e) => {
                            assert!(
                                e.is_transient() || matches!(e, Error::PoolExhausted),
                                "worker {t}: {e:?}"
                            );
                            errs[t].fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                    i += 1;
                }
                acked
            })
        })
        .collect();

    wait_until("acks before the restart", || {
        acks.iter().all(|a| a.load(Ordering::SeqCst) >= 5)
    });
    a.shutdown();
    drop(a);
    proxy.point(None);
    wait_until("every worker to see the outage", || {
        errs.iter().all(|e| e.load(Ordering::SeqCst) >= 1)
    });
    let before: Vec<usize> = acks.iter().map(|a| a.load(Ordering::SeqCst)).collect();
    let b = start_in(&dir.0, None);
    proxy.point(Some(b.local_addr()));
    wait_until("acks after the restart", || {
        acks.iter()
            .zip(&before)
            .all(|(a, b)| a.load(Ordering::SeqCst) >= b + 5)
    });
    stop.store(true, Ordering::SeqCst);

    let mut c = Client::connect(b.local_addr()).unwrap();
    for w in workers {
        for key in w.join().unwrap() {
            let i = key.split(':').nth(1).unwrap().parse::<usize>().unwrap();
            assert_eq!(
                c.get(&key).unwrap(),
                Some(i.to_string()),
                "acked write {key} lost"
            );
        }
    }
    assert!(pool.open() <= 4);
    b.shutdown();
}

// ---- SHUTTING_DOWN mid-stream ----

#[test]
fn shutting_down_on_a_request_is_retried_on_a_new_connection() {
    let f = fake(|n, mut s| {
        welcome(&mut s);
        if n == 0 {
            let (id, req) = read_req(&mut s).unwrap();
            send(&mut s, id, answer(&req));
            let (id, _) = read_req(&mut s).unwrap();
            shutting_down(&mut s, id);
        } else {
            while let Some((id, req)) = read_req(&mut s) {
                send(&mut s, id, answer(&req));
            }
        }
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    c.put("a", "1").unwrap();
    c.put("b", "2").unwrap();
    c.ping().unwrap();
    assert_eq!(f.accepts(), 2);
}

#[test]
fn an_unsolicited_id_0_shutting_down_while_idle_is_transient() {
    let f = fake(|n, mut s| {
        welcome(&mut s);
        if n == 0 {
            let (id, req) = read_req(&mut s).unwrap();
            send(&mut s, id, answer(&req));
            // the server stops between requests: an id-0 error, then EOF
            shutting_down(&mut s, 0);
        } else {
            while let Some((id, req)) = read_req(&mut s) {
                send(&mut s, id, answer(&req));
            }
        }
    });
    let mut c = Client::connect_with(f.addr, fast().retry(Retry::none())).unwrap();
    c.ping().unwrap();
    wait_until("the fake to hang up", || f.accepts() == 1);
    std::thread::sleep(Duration::from_millis(20));
    let e = c.ping().unwrap_err();
    assert!(e.is_transient(), "{e:?}");
    assert!(!c.is_connected());
    // the same client reconnects by itself
    c.ping().unwrap();
    assert_eq!(f.accepts(), 2);
}

#[test]
fn shutting_down_during_the_handshake_is_retried() {
    let f = fake(|n, mut s| {
        if n == 0 {
            let (id, _) = read_req(&mut s).unwrap();
            shutting_down(&mut s, id);
        } else {
            welcome(&mut s);
            while let Some((id, req)) = read_req(&mut s) {
                send(&mut s, id, answer(&req));
            }
        }
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    c.ping().unwrap();
    assert_eq!(f.accepts(), 2);
}

// ---- a scan cut short ----

#[test]
fn a_scan_ended_by_an_engine_error_leaves_the_client_usable() {
    let f = fake(|_, mut s| {
        welcome(&mut s);
        let (id, _) = read_req(&mut s).unwrap();
        send(&mut s, id, rows(&[("a", "1"), ("b", "2")], Some("c")));
        let (id, _) = read_req(&mut s).unwrap();
        send(
            &mut s,
            id,
            Response::Error {
                code: ErrorCode::ENGINE,
                message: "disk on fire".into(),
            },
        );
        while let Some((id, req)) = read_req(&mut s) {
            send(&mut s, id, answer(&req));
        }
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    let mut it = c.scan(..);
    assert_eq!(it.next().unwrap().unwrap().0, "a");
    assert_eq!(it.next().unwrap().unwrap().0, "b");
    let e = it.next().unwrap().unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::ENGINE), "{e:?}");
    assert!(it.next().is_none());
    assert!(it.next().is_none());
    drop(it);
    // ENGINE keeps the connection: no reconnect
    assert!(c.is_connected());
    c.put("x", "y").unwrap();
    assert_eq!(f.accepts(), 1);
}

#[test]
fn a_scan_ended_by_shutting_down_without_retries_then_reconnects() {
    let f = fake(|n, mut s| {
        welcome(&mut s);
        if n == 0 {
            let (id, _) = read_req(&mut s).unwrap();
            send(&mut s, id, rows(&[("a", "1")], Some("b")));
            let (id, _) = read_req(&mut s).unwrap();
            shutting_down(&mut s, id);
        } else {
            while let Some((id, req)) = read_req(&mut s) {
                send(&mut s, id, answer(&req));
            }
        }
    });
    let mut c = Client::connect_with(f.addr, fast().retry(Retry::none())).unwrap();
    let got: Vec<_> = c.scan("a"..).collect();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0].as_ref().unwrap().0, "a");
    let e = got[1].as_ref().unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::SHUTTING_DOWN), "{e:?}");
    assert!(e.is_transient());
    assert!(!c.is_connected());
    c.ping().unwrap();
    assert_eq!(f.accepts(), 2);
}

#[test]
fn a_scan_resumes_from_its_cursor_after_a_retried_shutting_down() {
    let f = fake(|n, mut s| {
        welcome(&mut s);
        if n == 0 {
            let (id, _) = read_req(&mut s).unwrap();
            send(&mut s, id, rows(&[("a", "1"), ("b", "2")], Some("c")));
            let (id, _) = read_req(&mut s).unwrap();
            shutting_down(&mut s, id);
        } else {
            let (id, req) = read_req(&mut s).unwrap();
            let r = match req {
                Request::Scan { start, end, .. }
                    if start.as_deref() == Some("c") && end.as_deref() == Some("z") =>
                {
                    rows(&[("c", "3")], None)
                }
                other => Response::Error {
                    code: ErrorCode::BAD_REQUEST,
                    message: format!("resumed wrong: {other:?}"),
                },
            };
            send(&mut s, id, r);
        }
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    let got: Vec<_> = c.scan("a".."z").map(|r| r.unwrap()).collect();
    assert_eq!(
        got.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
        ["a", "b", "c"]
    );
    assert_eq!(f.accepts(), 2);
}

#[test]
fn a_scan_ended_by_garbage_drops_the_stream_and_the_client_reconnects() {
    let f = fake(|n, mut s| {
        welcome(&mut s);
        if n == 0 {
            let (id, _) = read_req(&mut s).unwrap();
            send(&mut s, id, rows(&[("a", "1")], Some("b")));
            let _ = read_req(&mut s).unwrap();
            let _ = s.write_all(b"\xFF\xFF\xFF\xFF garbage garbage garbage");
            std::thread::sleep(Duration::from_millis(200));
        } else {
            while let Some((id, req)) = read_req(&mut s) {
                send(&mut s, id, answer(&req));
            }
        }
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    let got: Vec<_> = c.scan(..).collect();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(matches!(got[1], Err(Error::Protocol(_))), "{:?}", got[1]);
    // a protocol error is not retried, but the stream is gone
    assert!(!c.is_connected());
    c.ping().unwrap();
    assert_eq!(f.accepts(), 2);
}

// ---- pool contention ----

#[test]
fn a_contended_pool_survives_odd_drops_and_loses_no_update() {
    const THREADS: usize = 12;
    const ROUNDS: usize = 40;
    const SIZE: usize = 3;
    let dir = TestDir::new();
    let srv = start_in(&dir.0, None);
    let pool = Pool::new(
        srv.local_addr(),
        fast().checkout_timeout(Duration::from_millis(20)),
        SIZE,
    )
    .unwrap();
    pool.put("seed:a", "1").unwrap();
    pool.put("seed:b", "2").unwrap();
    let exhausted = Arc::new(AtomicUsize::new(0));

    let threads: Vec<_> = (0..THREADS)
        .map(|t| {
            let (pool, exhausted) = (pool.clone(), exhausted.clone());
            std::thread::spawn(move || {
                let key = format!("t{t}");
                let mut last = None;
                for i in 0..ROUNDS {
                    assert!(pool.open() <= SIZE);
                    let value = i.to_string();
                    let r: Result<(), Error> = match (t + i) % 6 {
                        // plain
                        0 => pool.put(&key, &value),
                        // a panic while holding an acked connection
                        1 => {
                            let p = pool.clone();
                            let (k, v) = (key.clone(), value.clone());
                            let r =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                                    let mut c = match p.checkout() {
                                        Ok(c) => c,
                                        Err(e) => return Err(e),
                                    };
                                    c.put(&k, &v)?;
                                    panic!("qa: deliberate panic while checked out");
                                }));
                            match r {
                                Ok(Err(e)) => Err(e),
                                Ok(Ok(())) => unreachable!(),
                                Err(_) => Ok(()), // the put was acked first
                            }
                        }
                        // refused input, then dropped: the connection is fine
                        2 => pool.checkout().and_then(|mut c| {
                            let e = c.put(&"k".repeat(MAX_KEY_LEN + 1), "v").unwrap_err();
                            assert!(matches!(e, Error::InvalidInput(_)), "{e:?}");
                            assert!(c.is_connected());
                            c.put(&key, &value)
                        }),
                        // a scan dropped after one row
                        3 => pool.checkout().and_then(|mut c| {
                            c.put(&key, &value)?;
                            let first = c.scan("seed:"..).next().unwrap()?;
                            assert_eq!(first.0, "seed:a");
                            Ok(())
                        }),
                        // checked out, never used
                        4 => pool
                            .checkout()
                            .map(|_| ())
                            .and_then(|()| pool.put(&key, &value)),
                        // several requests on one checkout
                        _ => pool.checkout().and_then(|mut c| {
                            c.ping()?;
                            c.put(&key, &value)?;
                            assert_eq!(c.get(&key)?, Some(value.clone()));
                            Ok(())
                        }),
                    };
                    match r {
                        Ok(()) => last = Some(value),
                        Err(Error::PoolExhausted) => {
                            exhausted.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(e) => panic!("thread {t} round {i}: {e:?}"),
                    }
                }
                (key, last)
            })
        })
        .collect();

    let mut finals = Vec::new();
    for t in threads {
        finals.push(t.join().expect("a worker failed"));
    }
    assert!(pool.open() <= SIZE, "open {}", pool.open());
    // no slot leaked: every slot can be held at once
    let held: Vec<_> = (0..SIZE).map(|_| pool.checkout().unwrap()).collect();
    assert!(matches!(pool.checkout(), Err(Error::PoolExhausted)));
    drop(held);
    for (key, last) in finals {
        assert_eq!(pool.get(&key).unwrap(), last, "lost update on {key}");
    }
    srv.shutdown();
}

#[test]
fn a_zero_checkout_timeout_fails_fast_when_full_and_never_leaks() {
    let f = fake(|_, mut s| {
        welcome(&mut s);
        while let Some((id, req)) = read_req(&mut s) {
            send(&mut s, id, answer(&req));
        }
    });
    let pool = Pool::new(f.addr, fast().checkout_timeout(Duration::ZERO), 1).unwrap();
    let held = pool.checkout().unwrap();
    for _ in 0..50 {
        assert!(matches!(pool.checkout(), Err(Error::PoolExhausted)));
    }
    assert!(!Error::PoolExhausted.is_transient());
    drop(held);
    pool.ping().unwrap();
    assert_eq!(pool.open(), 1);
    assert_eq!(f.accepts(), 1);
}

// ---- edge-size and unicode keys and values ----

#[test]
fn unicode_empty_and_largest_keys_and_values_round_trip() {
    let dir = TestDir::new();
    let srv = start_in(&dir.0, None);
    let mut c = Client::connect(srv.local_addr()).unwrap();

    let max_key_ascii = "k".repeat(MAX_KEY_LEN);
    // 4-byte chars filling the key limit exactly
    let max_key_emoji = "\u{1F980}".repeat(MAX_KEY_LEN / 4);
    assert_eq!(max_key_emoji.len(), MAX_KEY_LEN);
    let max_value = "v".repeat(MAX_VALUE_LEN);
    let max_value_mb = "\u{00E9}".repeat(MAX_VALUE_LEN / 2);
    let cases: Vec<(String, String)> = vec![
        ("".into(), "empty key".into()),
        ("empty value".into(), "".into()),
        ("日本語のキー".into(), "値 \u{1F600}".into()),
        ("nul\0inside".into(), "nul\0value".into()),
        ("combining e\u{0301}".into(), "\u{FEFF}bom".into()),
        (max_key_ascii.clone(), "short".into()),
        ("max value".into(), max_value.clone()),
        (max_key_emoji.clone(), max_value_mb.clone()),
    ];
    for (k, v) in &cases {
        c.put(k, v)
            .unwrap_or_else(|e| panic!("put {:?}: {e:?}", trunc(k)));
    }
    for (k, v) in &cases {
        let got = c
            .get(k)
            .unwrap()
            .unwrap_or_else(|| panic!("{:?} missing", trunc(k)));
        assert!(got == *v, "value of {:?} changed", trunc(k));
    }
    // one over the limits: refused locally, connection kept
    let e = c.put(&"k".repeat(MAX_KEY_LEN + 1), "v").unwrap_err();
    assert!(matches!(e, Error::InvalidInput(_)), "{e:?}");
    let e = c.put("k", &"v".repeat(MAX_VALUE_LEN + 1)).unwrap_err();
    assert!(matches!(e, Error::InvalidInput(_)), "{e:?}");
    assert!(c.is_connected());

    // a range bounded by the largest emoji key
    let tail: Vec<_> = c
        .scan(max_key_emoji.as_str()..)
        .map(|r| r.unwrap().0)
        .collect();
    assert_eq!(tail, std::slice::from_ref(&max_key_emoji));
    for (k, _) in &cases {
        c.delete(k).unwrap();
        assert_eq!(c.get(k).unwrap(), None);
    }
    srv.shutdown();
}

/// BUG (#20): a page that ends on a largest key gets a cursor of that key
/// plus a zero byte (MAX_KEY_LEN + 1 bytes). The server accepts it as a
/// SCAN start, but `Client::scan_page` runs `check_key` on it and the
/// iterator ends with InvalidInput.
#[test]
fn a_scan_continues_past_a_largest_key() {
    let dir = TestDir::new();
    let srv = start_in(&dir.0, None);
    let mut c = Client::connect(srv.local_addr()).unwrap();
    let big = "a".repeat(MAX_KEY_LEN);
    c.put(&big, "1").unwrap();
    c.put("b", "2").unwrap();
    let page = c.scan_page(None, None, 1).unwrap();
    assert_eq!(page.next.as_ref().map(String::len), Some(MAX_KEY_LEN + 1));
    // the server's own cursor, handed back
    let page2 = c.scan_page(page.next.as_deref(), None, 1);
    assert!(page2.is_ok(), "{page2:?}");
    // and the iterator crosses it; a largest row (key + value) included
    c.put(&big, &"v".repeat(MAX_VALUE_LEN)).unwrap();
    let all: Vec<_> = c.scan(..).collect();
    assert_eq!(
        all.len(),
        2,
        "{:?}",
        all.iter()
            .map(|r| r.as_ref().map(|r| r.0.len()))
            .collect::<Vec<_>>()
    );
    assert!(all.iter().all(|r| r.is_ok()));
    srv.shutdown();
}

fn trunc(s: &str) -> String {
    s.chars().take(20).collect()
}

// ---- request ids ----

#[test]
fn request_ids_start_at_1_never_repeat_and_restart_on_reconnect() {
    let seen: Arc<Mutex<Vec<(usize, u32)>>> = Arc::default();
    let s2 = seen.clone();
    let f = fake(move |n, mut s| {
        let id = welcome(&mut s);
        s2.lock().unwrap().push((n, id));
        for _ in 0..5 {
            let Some((id, req)) = read_req(&mut s) else {
                return;
            };
            s2.lock().unwrap().push((n, id));
            send(&mut s, id, answer(&req));
        }
        // hang up after 5 requests
    });
    let mut c = Client::connect_with(f.addr, fast()).unwrap();
    for i in 0..12 {
        c.put(&format!("k{i}"), "v").unwrap();
    }
    let seen = seen.lock().unwrap().clone();
    for conn in 0..f.accepts() {
        let ids: Vec<u32> = seen
            .iter()
            .filter(|(n, _)| *n == conn)
            .map(|(_, id)| *id)
            .collect();
        assert_eq!(ids.first(), Some(&1), "conn {conn}: {ids:?}");
        assert!(ids.iter().all(|&id| id != 0), "conn {conn}: {ids:?}");
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "conn {conn}: {ids:?}");
    }
}

// ---- Debug never shows the password ----

#[test]
fn debug_output_never_contains_the_password() {
    const SECRET: &str = "s3cr3t-hunter2-zebra";
    let opts = Options::new().login("alice", SECRET);
    for s in [format!("{opts:?}"), format!("{opts:#?}")] {
        assert!(!s.contains(SECRET), "{s}");
        assert!(s.contains("alice"), "{s}");
    }

    let dir = TestDir::new();
    let mut users = UsersFile::new(&std_env(), MIN_ITERATIONS).unwrap();
    users.set_password(&std_env(), "alice", SECRET).unwrap();
    let srv = start_in(&dir.0, Some(Arc::new(users)));
    let c = Client::connect_with(srv.local_addr(), opts.clone()).unwrap();
    // the cache now holds the salted password too
    let pool = Pool::new(srv.local_addr(), opts.clone(), 2).unwrap();
    let pc = pool.checkout().unwrap();
    let wrong = Options::new().login("alice", "not-the-SECRET-x");
    let e = Client::connect_with(srv.local_addr(), wrong).unwrap_err();
    for s in [
        format!("{opts:?}"),
        format!("{c:?}"),
        format!("{c:#?}"),
        format!("{pool:?}"),
        format!("{:?}", *pc),
        format!("{e:?}"),
        format!("{e}"),
    ] {
        assert!(!s.contains(SECRET), "{s}");
        assert!(!s.contains("not-the-SECRET-x"), "{s}");
    }
    drop(pc);
    srv.shutdown();
}
