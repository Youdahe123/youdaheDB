//! Attacks on the Rust client (#20) from a hostile or impersonating server:
//! fake `TcpListener`s on 127.0.0.1 that lie in one way each, a mutation
//! loop over valid server transcripts, and one bug against the real server.
//!
//! A test that fails here is a finding; it asserts the safe behaviour.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use youdaheDB::client::{Client, Error, Options, Pool, Retry};
use youdaheDB::crypto::{base64_decode, hmac_sha256, pbkdf2_hmac_sha256, sha256};
use youdaheDB::env::std_env;
use youdaheDB::scram::{ServerSession, Verifier, MIN_ITERATIONS};
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{
    self, ErrorCode, Request, Response, MAX_FRAME, MAX_KEY_LEN, MAX_RESPONSE_FRAME,
};
use youdaheDB::Engine;

const PW: &str = "s3cret-Pa55word";
const USER: &str = "alice";

// ---- helpers ----

struct Fake {
    addr: SocketAddr,
    accepts: Arc<AtomicUsize>,
}

impl Fake {
    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }
}

/// Runs `handler(connection number, stream)` on a thread per connection.
fn fake(handler: impl Fn(usize, TcpStream) + Send + Sync + 'static) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let a = accepts.clone();
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(s) = s else { return };
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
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

fn welcome_frame(id: u32) -> Vec<u8> {
    Response::Welcome {
        version: 1,
        capabilities: 0,
    }
    .encode(id)
}

fn error_frame(id: u32, code: ErrorCode) -> Vec<u8> {
    Response::Error {
        code,
        message: "no".into(),
    }
    .encode(id)
}

/// Reads until the client goes away, so the client never sees a reset.
fn drain(s: &mut TcpStream) {
    let _ = s.shutdown(Shutdown::Write);
    let mut buf = [0u8; 4096];
    while matches!(s.read(&mut buf), Ok(n) if n > 0) {}
}

fn opts() -> Options {
    Options::new()
        .retry(Retry::none())
        .io_timeout(Duration::from_millis(500))
        .connect_timeout(Duration::from_millis(500))
}

fn fast_retry() -> Retry {
    Retry {
        attempts: 3,
        base: Duration::from_millis(1),
        max: Duration::from_millis(2),
    }
}

fn login() -> Options {
    opts().login(USER, PW)
}

fn protocol(r: Result<impl std::fmt::Debug, Error>) -> String {
    match r {
        Err(Error::Protocol(m)) => m,
        other => panic!("expected a protocol error, got {other:?}"),
    }
}

/// A login server's first half: reads Hello and client-first, returns the
/// session (over `v`) and the server-first text, or None if the client left.
fn start_login(s: &mut TcpStream, v: &Verifier) -> Option<(ServerSession, String, String)> {
    let (_, hello) = read_req(s)?;
    assert!(matches!(hello, Request::Hello { .. }));
    let (_, auth) = read_req(s)?;
    let Request::Auth { data } = auth else {
        panic!("{auth:?}")
    };
    let (sess, first) = ServerSession::start(&data, |_| (v.clone(), true), "SRVNONCE").ok()?;
    Some((sess, first, data))
}

fn verifier(salt: &[u8]) -> Verifier {
    Verifier::from_password(PW, salt, MIN_ITERATIONS)
}

/// A complete, honest login server answering `n` requests.
fn serve_login(s: &mut TcpStream, v: &Verifier, n: usize) {
    let Some((sess, first, _)) = start_login(s, v) else {
        return;
    };
    send(s, 2, Response::AuthReply { data: first });
    let Some((_, Request::Auth { data })) = read_req(s) else {
        return;
    };
    let fin = sess.finish(&data).unwrap();
    send(s, 3, Response::AuthReply { data: fin });
    let _ = s.write_all(&welcome_frame(1));
    serve_ops(s, n);
}

fn serve_ops(s: &mut TcpStream, n: usize) {
    for _ in 0..n {
        let Some((id, req)) = read_req(s) else { return };
        let r = match req {
            Request::Ping => Response::Pong,
            Request::Get { .. } => Response::Value(None),
            Request::Scan { .. } => Response::Rows {
                rows: vec![],
                next: None,
            },
            _ => Response::Ok,
        };
        send(s, id, r);
    }
}

/// Runs `f` on a thread and fails the test if it takes longer than `limit`,
/// so a hang is a failure, not a stuck test run.
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit)
        .unwrap_or_else(|_| panic!("did not finish within {limit:?}"))
}

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---- finding: the client refuses the real server's own scan cursor ----

/// A page that ends on a key of exactly MAX_KEY_LEN bytes gets the cursor
/// `key + "\0"`, one byte over the limit. The server accepts it as a scan
/// start, but `Client::scan_page` runs `check_key` on it and the iterator
/// stops with InvalidInput: every row after it is unreachable.
#[test]
fn scan_continues_past_a_page_ending_on_a_max_length_key() {
    let dir = TestDir(std::env::temp_dir().join(format!(
        "ydb-sec-client-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::SeqCst)
    )));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    let engine = Engine::open(dir.0.join("db").to_str().unwrap()).unwrap();
    let server = Server::start(
        engine,
        &std_env(),
        ServerConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            ..ServerConfig::default()
        },
    )
    .unwrap();
    let o = opts().io_timeout(Duration::from_secs(20));
    let mut c = Client::connect_with(server.local_addr(), o).unwrap();
    let long = "a".repeat(MAX_KEY_LEN);
    // the two rows don't fit one 4 MiB page: the page ends on `long`
    c.put(&long, &"x".repeat(4_000_000)).unwrap();
    c.put("b", &"y".repeat(300_000)).unwrap();
    let got: Result<Vec<String>, Error> = c.scan(..).map(|r| r.map(|(k, _)| k)).collect();
    server.shutdown();
    let keys = got.expect("scan over two rows");
    assert_eq!(keys, vec![long, "b".to_string()]);
}

// ---- finding: a scan never checks that its cursor moves forward ----

/// A server answering every page with no rows and the same cursor keeps
/// one `Scan::next()` call looping, one round trip after another, without
/// ever returning. The fake gives up after 300 pages so the test ends.
#[test]
fn scan_with_a_cursor_that_does_not_advance_stops() {
    let pages = Arc::new(AtomicUsize::new(0));
    let p = pages.clone();
    let f = fake(move |_, mut s| {
        let _ = read_req(&mut s);
        let _ = s.write_all(&welcome_frame(1));
        while p.load(Ordering::SeqCst) < 300 {
            let Some((id, _)) = read_req(&mut s) else {
                return;
            };
            p.fetch_add(1, Ordering::SeqCst);
            send(
                &mut s,
                id,
                Response::Rows {
                    rows: vec![],
                    next: Some("a".into()),
                },
            );
        }
    });
    let addr = f.addr;
    let first = within(Duration::from_secs(20), move || {
        let mut c = Client::connect_with(addr, opts()).unwrap();
        c.scan(..).next().map(|r| r.is_ok())
    });
    let served = pages.load(Ordering::SeqCst);
    assert!(
        served <= 2,
        "one Scan::next() made {served} round trips on a cursor that never moved \
         (ended with {first:?})"
    );
}

/// The same lie with a row in each page: the iterator yields the row again
/// and again, forever, all Ok.
#[test]
fn scan_with_a_cursor_going_backwards_does_not_repeat_rows() {
    let f = fake(|_, mut s| {
        let _ = read_req(&mut s);
        let _ = s.write_all(&welcome_frame(1));
        while let Some((id, _)) = read_req(&mut s) {
            send(
                &mut s,
                id,
                Response::Rows {
                    rows: vec![("m".into(), "1".into())],
                    next: Some("a".into()),
                },
            );
        }
    });
    let mut c = Client::connect_with(f.addr, opts()).unwrap();
    let rows: Vec<_> = c.scan(..).take(50).collect();
    let ok = rows.iter().filter(|r| r.is_ok()).count();
    assert!(
        ok <= 1,
        "the scan yielded the same row {ok} times: rows must move forward"
    );
}

// ---- login bypass ----

fn fake_login(
    step: impl Fn(&mut TcpStream, ServerSession, String) + Send + Sync + 'static,
) -> Fake {
    let v = verifier(b"salt-for-fake");
    fake(move |_, mut s| {
        if let Some((sess, first, _)) = start_login(&mut s, &v) {
            step(&mut s, sess, first);
        }
        drain(&mut s);
    })
}

#[test]
fn welcome_instead_of_server_first_is_refused() {
    let f = fake_login(|s, _, _| {
        let _ = s.write_all(&welcome_frame(1));
    });
    assert!(protocol(Client::connect_with(f.addr, login())).contains("skipped"));
}

#[test]
fn welcome_instead_of_server_final_is_refused() {
    let f = fake_login(|s, _, first| {
        send(s, 2, Response::AuthReply { data: first });
        let _ = read_req(s);
        let _ = s.write_all(&welcome_frame(1));
    });
    protocol(Client::connect_with(f.addr, login()));
}

#[test]
fn welcome_after_a_wrong_or_missing_signature_is_refused() {
    // each lie in place of the server-final, then a WELCOME
    for lie in [
        "v=".to_string(),
        "v=AAAA".to_string(),
        format!("v={}", youdaheDB::crypto::base64_encode(&[0u8; 32])),
        "e=other-error".to_string(),
        "x=1".to_string(),
        String::new(),
    ] {
        let l = lie.clone();
        let f = fake_login(move |s, _, first| {
            send(s, 2, Response::AuthReply { data: first });
            let _ = read_req(s);
            send(s, 3, Response::AuthReply { data: l.clone() });
            let _ = s.write_all(&welcome_frame(1));
        });
        let r = Client::connect_with(f.addr, login().retry(fast_retry()));
        protocol(r);
        assert_eq!(f.accepts(), 1, "{lie:?} was retried");
    }
}

#[test]
fn server_first_replayed_as_server_final_is_refused() {
    let f = fake_login(|s, _, first| {
        send(
            s,
            2,
            Response::AuthReply {
                data: first.clone(),
            },
        );
        let _ = read_req(s);
        send(s, 3, Response::AuthReply { data: first });
        let _ = s.write_all(&welcome_frame(1));
    });
    protocol(Client::connect_with(f.addr, login()));
}

#[test]
fn replies_under_the_wrong_id_are_refused() {
    // (id of the server-first, id of the server-final)
    for (a, b) in [(1, 3), (3, 3), (0, 3), (2, 2), (2, 1), (2, 0), (2, 4)] {
        let f = fake_login(move |s, sess, first| {
            send(s, a, Response::AuthReply { data: first });
            let Some((_, Request::Auth { data })) = read_req(s) else {
                return;
            };
            let fin = sess.finish(&data).unwrap();
            send(s, b, Response::AuthReply { data: fin });
            let _ = s.write_all(&welcome_frame(1));
        });
        protocol(Client::connect_with(f.addr, login()));
    }
}

#[test]
fn a_real_login_then_welcome_under_the_wrong_id_is_refused() {
    for wid in [0, 2, 3, 4, u32::MAX] {
        let v = verifier(b"salt-for-fake");
        let f = fake(move |_, mut s| {
            let Some((sess, first, _)) = start_login(&mut s, &v) else {
                return;
            };
            send(&mut s, 2, Response::AuthReply { data: first });
            let Some((_, Request::Auth { data })) = read_req(&mut s) else {
                return;
            };
            send(
                &mut s,
                3,
                Response::AuthReply {
                    data: sess.finish(&data).unwrap(),
                },
            );
            let _ = s.write_all(&welcome_frame(wid));
            drain(&mut s);
        });
        protocol(Client::connect_with(f.addr, login()));
    }
}

#[test]
fn stray_frames_after_welcome_never_answer_the_next_request() {
    // an unsolicited VALUE right after WELCOME, under ids that aren't the GET's
    for (stray_id, stray) in [
        (99, Response::Value(Some("evil".into()))),
        (1, Response::Value(Some("evil".into()))),
        (3, Response::AuthReply { data: "v=x".into() }),
    ] {
        let st = stray.clone();
        let f = fake(move |_, mut s| {
            let _ = read_req(&mut s);
            let _ = s.write_all(&welcome_frame(1));
            send(&mut s, stray_id, st.clone());
            serve_ops(&mut s, 5);
            drain(&mut s);
        });
        let pool = Pool::new(f.addr, opts(), 1).unwrap();
        let r = pool.get("k");
        assert!(
            matches!(r, Err(Error::Protocol(_))),
            "{stray:?} under {stray_id}: {r:?}"
        );
        assert_eq!(
            pool.open(),
            0,
            "a desynced connection went back to the pool"
        );
    }
}

/// Not a client bug, a property of SCRAM without TLS: an impersonating
/// server picks salt and iterations (down to 4096, whatever the real server
/// uses), and the client sends its proof before the server proves anything.
/// The proof is then enough to test password guesses offline at 4096
/// iterations each. The design's `min_iterations` option would bound this;
/// `Options` has no such knob.
#[test]
fn impersonator_gets_a_proof_crackable_at_the_minimum_iterations() {
    let captured = Arc::new(Mutex::new(None));
    let cap = captured.clone();
    let f = fake(move |_, mut s| {
        let _ = read_req(&mut s);
        let Some((_, Request::Auth { data: cf })) = read_req(&mut s) else {
            return;
        };
        let nonce = cf.split(",r=").nth(1).unwrap().to_string();
        let first = format!("r={nonce}X,s=AAAA,i={MIN_ITERATIONS}");
        send(
            &mut s,
            2,
            Response::AuthReply {
                data: first.clone(),
            },
        );
        if let Some((_, Request::Auth { data })) = read_req(&mut s) {
            *cap.lock().unwrap() = Some((cf, first, data));
        }
        drain(&mut s);
    });
    // the client fails at the end, but only after sending the proof
    assert!(Client::connect_with(f.addr, login()).is_err());
    let (cf, first, fin) = captured.lock().unwrap().take().expect("client-final");
    let (without_proof, proof) = fin.rsplit_once(",p=").unwrap();
    let auth_msg = format!("{},{first},{without_proof}", &cf[3..]);
    let proof = base64_decode(proof).unwrap();
    let cracks = |guess: &str| {
        let salted = pbkdf2_hmac_sha256(guess.as_bytes(), &[0, 0, 0], MIN_ITERATIONS);
        let ck = hmac_sha256(&salted, b"Client Key");
        let sig = hmac_sha256(&sha256(&ck), auth_msg.as_bytes());
        let p: Vec<u8> = ck.iter().zip(sig).map(|(a, b)| a ^ b).collect();
        p == proof
    };
    assert!(!cracks("wrong-guess"));
    assert!(cracks(PW), "offline guess at {MIN_ITERATIONS} iterations");
}

// ---- retry amplification ----

/// A server rotating its salt and hanging up after each proof makes every
/// try run PBKDF2 again; the tries stay at `attempts`, through a Pool too.
#[test]
fn rotating_salts_and_hangups_cost_at_most_attempts_logins() {
    let proofs = Arc::new(AtomicUsize::new(0));
    let p = proofs.clone();
    let f = fake(move |n, mut s| {
        let v = verifier(&(n as u32).to_le_bytes());
        if let Some((_, first, _)) = start_login(&mut s, &v) {
            send(&mut s, 2, Response::AuthReply { data: first });
            if read_req(&mut s).is_some() {
                p.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let o = login().retry(fast_retry());
    let r = Client::connect_with(f.addr, o.clone());
    assert!(matches!(r, Err(Error::Network(_))), "{r:?}");
    assert_eq!(f.accepts(), 3);
    let pool = Pool::new(f.addr, o, 4).unwrap();
    assert!(pool.put("k", "v").is_err());
    assert_eq!(
        f.accepts(),
        6,
        "a pool call made more than `attempts` logins"
    );
    assert!(proofs.load(Ordering::SeqCst) <= 6);
    assert_eq!(pool.open(), 0);
}

#[test]
fn permanent_failures_are_tried_once() {
    type Step = fn(&mut TcpStream, ServerSession, String);
    let steps: [(&str, Step); 5] = [
        ("AUTH_FAILED at final", |s, _, first| {
            send(s, 2, Response::AuthReply { data: first });
            let _ = read_req(s);
            let _ = s.write_all(&error_frame(3, ErrorCode::AUTH_FAILED));
        }),
        ("AUTH_FAILED id 0", |s, _, _| {
            let _ = s.write_all(&error_frame(0, ErrorCode::AUTH_FAILED));
        }),
        ("iterations over max", |s, _, first| {
            let first = first.replace(&format!("i={MIN_ITERATIONS}"), "i=9999999");
            send(s, 2, Response::AuthReply { data: first });
        }),
        ("garbage", |s, _, _| {
            let _ = s.write_all(&[0xFF; 64]);
        }),
        ("oversized frame", |s, _, _| {
            let _ = s.write_all(&(MAX_RESPONSE_FRAME + 1).to_le_bytes());
        }),
    ];
    for (what, step) in steps {
        let f = fake_login(step);
        let t = Instant::now();
        let r = Client::connect_with(f.addr, login().retry(fast_retry()));
        assert!(
            r.is_err() && !r.as_ref().unwrap_err().is_transient(),
            "{what}: {r:?}"
        );
        assert_eq!(f.accepts(), 1, "{what}: retried");
        assert!(t.elapsed() < Duration::from_secs(2), "{what}: slow");
    }
}

#[test]
fn busy_on_every_request_is_bounded_by_attempts() {
    let f = fake(|_, mut s| {
        let _ = read_req(&mut s);
        let _ = s.write_all(&welcome_frame(1));
        if let Some((id, _)) = read_req(&mut s) {
            let _ = s.write_all(&error_frame(id, ErrorCode::BUSY));
        }
        drain(&mut s);
    });
    let pool = Pool::new(f.addr, opts().retry(fast_retry()), 2).unwrap();
    let r = pool.put("k", "v");
    assert_eq!(
        r.as_ref().err().and_then(Error::code),
        Some(ErrorCode::BUSY)
    );
    assert_eq!(f.accepts(), 3);
    assert_eq!(pool.open(), 0);
}

// ---- slowloris and giant frames ----

fn trickle(s: &mut TcpStream, bytes: &[u8], gap: Duration) {
    for b in bytes {
        if s.write_all(&[*b]).is_err() {
            return;
        }
        std::thread::sleep(gap);
    }
}

#[test]
fn trickled_handshake_and_answer_hit_the_deadline() {
    let gap = Duration::from_millis(100);
    // handshake: a WELCOME one byte per 100 ms (16 bytes = 1.6 s, past 300 ms)
    let f = fake(move |_, mut s| {
        let _ = read_req(&mut s);
        trickle(&mut s, &welcome_frame(1), gap);
    });
    let o = opts().io_timeout(Duration::from_millis(300));
    let t = Instant::now();
    let r = Client::connect_with(f.addr, o.clone().retry(fast_retry()));
    assert!(matches!(r, Err(Error::Network(_))), "{r:?}");
    assert!(
        t.elapsed() < Duration::from_millis(1600),
        "{:?}",
        t.elapsed()
    );

    // a request: fast WELCOME, trickled VALUE
    let f = fake(move |_, mut s| {
        let _ = read_req(&mut s);
        let _ = s.write_all(&welcome_frame(1));
        if let Some((id, _)) = read_req(&mut s) {
            trickle(&mut s, &Response::Value(Some("v".into())).encode(id), gap);
        }
    });
    let mut c = Client::connect_with(f.addr, o).unwrap();
    let t = Instant::now();
    assert!(matches!(c.get("k"), Err(Error::Network(_))));
    assert!(
        t.elapsed() < Duration::from_millis(1200),
        "{:?}",
        t.elapsed()
    );
}

#[test]
fn a_full_size_frame_of_junk_is_one_protocol_error() {
    let f = fake(|_, mut s| {
        let _ = read_req(&mut s);
        let _ = s.write_all(&welcome_frame(1));
        if let Some((id, _)) = read_req(&mut s) {
            let mut frame = MAX_RESPONSE_FRAME.to_le_bytes().to_vec();
            frame.extend([0x7E, 0]);
            frame.extend(id.to_le_bytes());
            frame.resize(4 + MAX_RESPONSE_FRAME as usize, b'z');
            let _ = s.write_all(&frame);
        }
        drain(&mut s);
    });
    let mut c = Client::connect_with(f.addr, opts().retry(fast_retry())).unwrap();
    protocol(c.get("k"));
    assert_eq!(f.accepts(), 1);
}

// ---- the pool under a hostile server ----

#[test]
fn pool_never_leaks_slots_or_deadlocks_under_a_hostile_server() {
    let good = Arc::new(AtomicBool::new(false));
    let g = good.clone();
    let f = fake(move |n, mut s| {
        let _ = read_req(&mut s);
        if g.load(Ordering::SeqCst) {
            let _ = s.write_all(&welcome_frame(1));
            serve_ops(&mut s, usize::MAX);
            return;
        }
        let _ = s.write_all(&welcome_frame(1));
        serve_ops(&mut s, n % 3);
        let Some((id, _)) = read_req(&mut s) else {
            return;
        };
        match n % 6 {
            0 => {}
            1 => {
                let _ = s.write_all(&[0xFF; 9]);
            }
            2 => {
                let _ = s.write_all(&error_frame(id, ErrorCode::BUSY));
            }
            3 => send(&mut s, id + 1, Response::Ok),
            4 => std::thread::sleep(Duration::from_millis(250)),
            _ => {
                let _ = s.write_all(&error_frame(0, ErrorCode::BAD_REQUEST));
            }
        }
        drain(&mut s);
    });
    let o = opts()
        .io_timeout(Duration::from_millis(150))
        .checkout_timeout(Duration::from_secs(3))
        .retry(fast_retry());
    let pool = Pool::new(f.addr, o, 3).unwrap();
    let p = pool.clone();
    within(Duration::from_secs(20), move || {
        let workers: Vec<_> = (0..8)
            .map(|i| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for j in 0..15 {
                        let k = format!("k{i}-{j}");
                        let _ = match j % 3 {
                            0 => p.put(&k, "v"),
                            1 => p.get(&k).map(|_| ()),
                            _ => p.scan_page(None, None, 10).map(|_| ()),
                        };
                        assert!(p.open() <= 3);
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
    });
    assert!(pool.open() <= 3);
    good.store(true, Ordering::SeqCst);
    // every slot is still usable: three held at once
    let held: Vec<_> = (0..3)
        .map(|_| {
            let mut c = pool.checkout().expect("a slot leaked");
            // an idle connection from the hostile phase still runs its old
            // script: its error (not transient) drops it, and the next
            // ping reconnects to the now-good server
            if c.ping().is_err() {
                assert!(!c.is_connected());
                c.ping().unwrap();
            }
            c
        })
        .collect();
    assert_eq!(pool.open(), 3);
    drop(held);
}

#[test]
fn salt_rotation_across_connections_never_uses_a_stale_key() {
    let salts = [b"salt-A".to_vec(), b"salt-B".to_vec()];
    let vs: Vec<Verifier> = salts.iter().map(|s| verifier(s)).collect();
    let f = fake(move |n, mut s| {
        serve_login(&mut s, &vs[n % 2], usize::MAX);
    });
    // clones share one cached key; the server alternates salts per connection
    let o = login();
    for i in 0..6 {
        let mut c = Client::connect_with(f.addr, o.clone()).unwrap();
        c.ping().unwrap_or_else(|e| panic!("connection {i}: {e}"));
    }
    let pool = Pool::new(f.addr, o, 2).unwrap();
    let mut a = pool.checkout().unwrap();
    let mut b = pool.checkout().unwrap();
    a.ping().unwrap();
    b.ping().unwrap();
}

// ---- password leakage ----

#[test]
fn the_password_never_shows_in_debug_display_or_errors() {
    let o = login();
    let mut texts = vec![format!("{o:?}"), format!("{o:#?}")];
    let f = fake_login(|s, _, first| {
        send(s, 2, Response::AuthReply { data: first });
        let _ = read_req(s);
        let _ = s.write_all(&error_frame(3, ErrorCode::AUTH_FAILED));
    });
    let e = Client::connect_with(f.addr, o.clone()).unwrap_err();
    texts.push(format!("{e} {e:?}"));
    let e = Client::connect_with(f.addr, opts().login("bad name!", PW)).unwrap_err();
    texts.push(format!("{e} {e:?}"));
    let pool = Pool::new(f.addr, o, 2).unwrap();
    texts.push(format!("{pool:?}"));
    let e = pool.ping().unwrap_err();
    texts.push(format!("{e} {e:?}"));
    for t in texts {
        assert!(!t.contains(PW), "{t}");
    }
}

// ---- mutation loop ----

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn mutate(rng: &mut Rng, mut b: Vec<u8>) -> Vec<u8> {
    for _ in 0..1 + rng.below(3) {
        if b.is_empty() {
            return b;
        }
        let i = rng.below(b.len());
        match rng.below(7) {
            0 => b[i] ^= 1 << rng.below(8),
            1 => b[i] = [0, 0xFF, 0x7F, 0x80, 1][rng.below(5)],
            2 => b.truncate(i),
            3 => {
                let j = rng.below(b.len());
                let (lo, hi) = (i.min(j), i.max(j));
                let dup = b[lo..hi].to_vec();
                b.splice(hi..hi, dup);
            }
            4 => {
                let v = [
                    0,
                    5,
                    6,
                    7,
                    0xFFFF_FFFF,
                    MAX_RESPONSE_FRAME,
                    MAX_RESPONSE_FRAME + 1,
                ][rng.below(7)];
                let end = (i + 4).min(b.len());
                let le = v.to_le_bytes();
                b[i..end].copy_from_slice(&le[..end - i]);
            }
            5 => b.insert(i, rng.next() as u8),
            _ => {
                b.remove(i);
            }
        }
    }
    b
}

/// Valid NONE transcripts, mutated, must never panic or hang the client.
#[test]
fn mutated_server_responses_never_panic_or_hang() {
    let script = Arc::new(Mutex::new(Vec::new()));
    let sc = script.clone();
    let f = fake(move |_, mut s| {
        let bytes = sc.lock().unwrap().clone();
        let _ = s.write_all(&bytes);
        drain(&mut s);
    });
    // NONE: hello 1, (2 unused), get 3, scan 4, ping 5, put 6
    let mut valid = welcome_frame(1);
    valid.extend(Response::Value(Some("v é".into())).encode(3));
    valid.extend(
        Response::Rows {
            rows: vec![("a".into(), "1".into()), ("b".into(), "".into())],
            next: Some("b\0".into()),
        }
        .encode(4),
    );
    valid.extend(Response::Pong.encode(5));
    valid.extend(error_frame(6, ErrorCode::ENGINE));
    let addr = f.addr;
    within(Duration::from_secs(25), move || {
        let mut rng = Rng(0x5EC0_C11E);
        let o = opts().io_timeout(Duration::from_millis(200));
        for _ in 0..600 {
            *script.lock().unwrap() = mutate(&mut rng, valid.clone());
            let Ok(mut c) = Client::connect_with(addr, o.clone()) else {
                continue;
            };
            let _ = c.get("k");
            let _ = c.scan_page(None, None, 5);
            let _ = c.ping();
            let _ = c.put("k", "v");
        }
    });
}

/// Whether the first frame of `out` is still AUTH_REPLY 3 carrying the
/// same signature bytes as `sig`.
fn same_signature(out: &[u8], sig: &[u8]) -> bool {
    let parse = |b: &[u8]| -> Option<Vec<u8>> {
        let f = wire::read_frame(&mut &b[..], MAX_RESPONSE_FRAME).ok()?;
        if f.id != 3 || f.flags != 0 {
            return None;
        }
        match Response::decode(f.kind, &f.body).ok()? {
            Response::AuthReply { data } => base64_decode(data.strip_prefix("v=")?),
            _ => None,
        }
    };
    parse(out).is_some() && parse(out) == parse(sig)
}

/// Mutated SCRAM replies: never a panic, a hang, or a login that succeeds
/// with a damaged server signature.
#[test]
fn mutated_login_replies_never_panic_or_skip_verification() {
    let seed = Arc::new(AtomicUsize::new(0));
    let sd = seed.clone();
    let tampered = Arc::new(AtomicBool::new(false));
    let tp = tampered.clone();
    let v = verifier(b"fuzz-salt");
    let f = fake(move |_, mut s| {
        let mut rng = Rng(sd.load(Ordering::SeqCst) as u64 | 1);
        let stage = rng.below(2);
        if let Some((sess, first, _)) = start_login(&mut s, &v) {
            let mut out = Response::AuthReply { data: first }.encode(2);
            if stage == 0 {
                out = mutate(&mut rng, out);
            }
            let _ = s.write_all(&out);
            if let Some((_, Request::Auth { data })) = read_req(&mut s) {
                if let Ok(fin) = sess.finish(&data) {
                    let sig = Response::AuthReply { data: fin }.encode(3);
                    let mut out = sig.clone();
                    if stage == 1 {
                        out = mutate(&mut rng, out);
                        tp.store(!same_signature(&out, &sig), Ordering::SeqCst);
                    }
                    out.extend(welcome_frame(1));
                    let _ = s.write_all(&out);
                }
            }
        }
        drain(&mut s);
    });
    let addr = f.addr;
    within(Duration::from_secs(25), move || {
        let o = login().io_timeout(Duration::from_millis(200));
        for i in 0..150usize {
            seed.store(i.wrapping_mul(0x9E37_79B9) + 7, Ordering::SeqCst);
            tampered.store(false, Ordering::SeqCst);
            let r = Client::connect_with(addr, o.clone());
            assert!(
                !(r.is_ok() && tampered.load(Ordering::SeqCst)),
                "case {i}: logged in after the server signature was damaged"
            );
        }
    });
}
