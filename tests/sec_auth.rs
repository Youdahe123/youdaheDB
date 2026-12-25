// Security tests for #117 (SCRAM-SHA-256 logins): an adversary on
// 127.0.0.1 against an in-process server, plus the users file and the
// SCRAM state machines as untrusted input.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use youdaheDB::crypto::{base64_decode, base64_encode};
use youdaheDB::env::{std_env, EnvRef, EnvStream};
use youdaheDB::scram::{ClientSession, ServerSession, Verifier, MECHANISM, MIN_ITERATIONS};
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::{self, kind, ErrorCode, Request, Response, MAX_RESPONSE_FRAME};
use youdaheDB::Engine;

static NEXT: AtomicU64 = AtomicU64::new(0);
const PASSWORD: &str = "correct horse";

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> TestDir {
        let p = std::env::temp_dir().join(format!(
            "ydb-secauth-{}-{}",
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

fn users() -> Arc<UsersFile> {
    let env = env();
    let mut u = UsersFile::new(&env, MIN_ITERATIONS).unwrap();
    u.set_password(&env, "alice", PASSWORD).unwrap();
    Arc::new(u)
}

fn start(tweak: impl FnOnce(&mut ServerConfig)) -> (TestDir, Server) {
    let dir = TestDir::new();
    let engine = Engine::open(dir.0.join("db").to_str().unwrap()).unwrap();
    let mut cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        users: Some(users()),
        ..ServerConfig::default()
    };
    tweak(&mut cfg);
    let server = Server::start(engine, &env(), cfg).unwrap();
    (dir, server)
}

struct Client {
    stream: Box<dyn EnvStream>,
}

impl Client {
    fn raw(server: &Server) -> Client {
        let stream = env()
            .connect(server.local_addr(), Duration::from_secs(2))
            .unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Client { stream }
    }

    fn send(&mut self, id: u32, req: &Request) {
        self.stream.write_all(&req.encode(id)).unwrap();
    }

    fn recv(&mut self) -> io::Result<(u32, Response)> {
        let f = wire::read_frame(&mut self.stream, MAX_RESPONSE_FRAME)?;
        Ok((f.id, Response::decode(f.kind, &f.body)?))
    }

    fn closed(&mut self) -> bool {
        let mut buf = [0u8; 64];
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

fn hello(mech: &str) -> Request {
    Request::Hello {
        min_version: 1,
        max_version: 1,
        capabilities: 0,
        mechanism: mech.into(),
    }
}

fn nonce() -> String {
    format!("secnonce{:016}", NEXT.fetch_add(1, Ordering::SeqCst))
}

fn auth(data: String) -> Request {
    Request::Auth { data }
}

fn code(r: &Response) -> Option<ErrorCode> {
    match r {
        Response::Error { code, .. } => Some(*code),
        _ => None,
    }
}

/// A full login: Ok(client) after a verified Welcome.
fn login(server: &Server, user: &str, password: &str) -> Result<Client, Response> {
    let mut c = Client::raw(server);
    c.send(1, &hello(MECHANISM));
    let mut s = ClientSession::new(user, password, &nonce()).unwrap();
    c.send(2, &auth(s.first()));
    let (_, first) = c.recv().unwrap();
    let Response::AuthReply { data } = first else {
        return Err(first);
    };
    c.send(3, &auth(s.respond(&data).unwrap()));
    let (_, last) = c.recv().unwrap();
    let Response::AuthReply { data } = last else {
        return Err(last);
    };
    s.verify(&data).expect("server signature");
    let (id, welcome) = c.recv().unwrap();
    assert_eq!(id, 1);
    assert!(matches!(welcome, Response::Welcome { .. }), "{welcome:?}");
    Ok(c)
}

fn wait_for(cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "condition never held");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---- the pentest's findings (#117), fixed: kept as regression tests ----

// User enumeration by timing: lookup() returns a known user's verifier
// after one map probe, but derives an unknown user's stand-in with three
// HMACs. The server sends server-first right after, with no delay, and an
// attacker who hangs up there pays no failure delay and holds no slot.
// Measured over TCP (probe_server_first_latency below): debug p50 38 us vs
// 81 us; release p50 34.0 us vs 36.0 us, so 1,800 cheap connections tell
// them apart.
#[test]
fn finding_unknown_user_lookup_costs_more_than_a_known_one() {
    let u = users();
    let time = |name: &str| {
        let mut best = Duration::MAX;
        for _ in 0..20 {
            let t = Instant::now();
            for _ in 0..200 {
                std::hint::black_box(u.lookup(std::hint::black_box(name)));
            }
            best = best.min(t.elapsed());
        }
        best
    };
    let known = time("alice");
    let unknown = time("alicf");
    assert!(
        unknown < known * 3 + Duration::from_micros(50),
        "unknown {unknown:?} vs known {known:?} per 200 lookups: enumeration by timing"
    );
}

// --add-user / --remove-user load, edit and rename with no lock: two admin
// commands at once lose one. Here a --remove-user (revocation) is undone by
// an --add-user that loaded the file before it and saved after.
#[test]
fn finding_concurrent_user_edits_undo_a_revocation() {
    let d = TestDir::new();
    let env = env();
    let path = d.0.join("users");
    let mut f = UsersFile::new(&env, MIN_ITERATIONS).unwrap();
    f.set_password(&env, "alice", PASSWORD).unwrap();
    f.set_password(&env, "mallory", "fired-yesterday").unwrap();
    f.save(&env, &path).unwrap();
    // what edit_users in src/bin/server.rs does, from two threads at once:
    // the remover holds the edit lock while slow; the adder must wait for it
    let p1 = path.clone();
    let e1 = env.clone();
    let remover = std::thread::spawn(move || {
        let _lock = UsersFile::lock_for_edit(&e1, &p1).unwrap();
        let mut f = UsersFile::load(&e1, &p1).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(f.remove("mallory"));
        f.save(&e1, &p1).unwrap(); // "removed user mallory"
    });
    std::thread::sleep(Duration::from_millis(50));
    {
        let _lock = UsersFile::lock_for_edit(&env, &path).unwrap();
        let mut f = UsersFile::load(&env, &path).unwrap();
        f.set_password(&env, "bob", "new hire pass").unwrap();
        f.save(&env, &path).unwrap(); // "added user bob"
    }
    remover.join().unwrap();
    let after = UsersFile::load(&env, &path).unwrap();
    assert!(after.contains("bob"));
    assert!(
        !after.contains("mallory"),
        "a removed user is back after a concurrent --add-user"
    );
}

// A users file whose salt isn't 16 bytes loads (">= 16" is the rule) and
// then that user's server-first salt is longer than every stand-in's.
#[test]
fn finding_a_long_salt_in_the_users_file_marks_the_user_as_real() {
    let d = TestDir::new();
    let env = env();
    let path = d.0.join("users");
    let mut f = UsersFile::new(&env, MIN_ITERATIONS).unwrap();
    f.set_password(&env, "alice", PASSWORD).unwrap();
    f.save(&env, &path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let v = Verifier::from_password(PASSWORD, &[7u8; 32], MIN_ITERATIONS);
    let line = format!(
        "alice:{}:{}:{}:{}",
        base64_encode(&v.salt),
        MIN_ITERATIONS,
        base64_encode(&v.stored_key),
        base64_encode(&v.server_key)
    );
    let text: Vec<String> = text
        .lines()
        .map(|l| {
            if l.starts_with("alice:") {
                line.clone()
            } else {
                l.to_string()
            }
        })
        .collect();
    std::fs::write(&path, text.join("\n") + "\n").unwrap();
    let Ok(loaded) = UsersFile::load(&env, &path) else {
        return; // refused at load: fixed
    };
    assert_eq!(
        loaded.lookup("alice").0.salt.len(),
        loaded.lookup("nobody").0.salt.len(),
        "salt length in server-first tells real users from stand-ins"
    );
}

// The measurement behind the timing finding. Run with
// `cargo test --release --test sec_auth -- --ignored --nocapture`.
#[test]
#[ignore]
fn probe_server_first_latency() {
    let (_d, server) = start(|cfg| {
        cfg.max_unauthenticated = 64;
        cfg.max_unauthenticated_per_ip = 64;
    });
    let mut samples = [Vec::new(), Vec::new()];
    for i in 0..2000u64 {
        let which = (i % 2) as usize;
        let name = ["alice", "alicf"][which];
        let mut c = Client::raw(&server);
        c.send(1, &hello(MECHANISM));
        let s = ClientSession::new(name, "x", &nonce()).unwrap();
        let frame = auth(s.first()).encode(2);
        let t = Instant::now();
        c.stream.write_all(&frame).unwrap();
        let (_, r) = c.recv().unwrap();
        let took = t.elapsed();
        assert!(matches!(r, Response::AuthReply { .. }));
        if i >= 200 {
            samples[which].push(took.as_nanos() as u64);
        }
    }
    for (name, s) in ["known", "unknown"].iter().zip(samples.iter_mut()) {
        s.sort_unstable();
        let q = |p: usize| s[s.len() * p / 100];
        println!("{name}: p10 {} p50 {} p90 {} ns", q(10), q(50), q(90));
    }
}

// ---- held up: bypass and protocol games ----

#[test]
fn a_pipelined_put_inside_the_login_is_never_executed() {
    let (_d, server) = start(|_| {});
    let mut c = Client::raw(&server);
    let s = ClientSession::new("alice", PASSWORD, &nonce()).unwrap();
    let mut burst = hello(MECHANISM).encode(1);
    burst.extend(auth(s.first()).encode(2));
    burst.extend(
        Request::Put {
            key: "pwned".into(),
            value: "1".into(),
        }
        .encode(3),
    );
    c.stream.write_all(&burst).unwrap();
    let (_, r) = c.recv().unwrap();
    assert!(matches!(r, Response::AuthReply { .. }), "{r:?}");
    let (id, r) = c.recv().unwrap();
    assert_eq!((id, code(&r)), (3, Some(ErrorCode::HANDSHAKE_REQUIRED)));
    assert!(c.closed());
    let mut a = login(&server, "alice", PASSWORD).unwrap();
    a.send(
        9,
        &Request::Get {
            key: "pwned".into(),
        },
    );
    let (_, r) = a.recv().unwrap();
    assert_eq!(r, Response::Value(None));
}

#[test]
fn auth_before_hello_and_requests_instead_of_auth_are_refused() {
    let (_d, server) = start(|_| {});
    let s = ClientSession::new("alice", PASSWORD, &nonce()).unwrap();
    let mut c = Client::raw(&server);
    c.send(1, &auth(s.first()));
    let (_, r) = c.recv().unwrap();
    assert_eq!(code(&r), Some(ErrorCode::HANDSHAKE_REQUIRED));
    assert!(c.closed());
    // a second Hello where the client-first goes
    let mut c = Client::raw(&server);
    c.send(1, &hello(MECHANISM));
    c.send(2, &hello("NONE"));
    let (_, r) = c.recv().unwrap();
    assert_eq!(code(&r), Some(ErrorCode::HANDSHAKE_REQUIRED));
    assert!(c.closed());
    // mechanism names are exact
    for mech in [
        "scram-sha-256",
        "SCRAM-SHA-256\0",
        "SCRAM-SHA-256-PLUS",
        "",
        "NONE",
    ] {
        let mut c = Client::raw(&server);
        c.send(1, &hello(mech));
        let (_, r) = c.recv().unwrap();
        assert_eq!(code(&r), Some(ErrorCode::AUTH_FAILED), "{mech:?}");
    }
    // AUTH with flags set, and a non-AUTH kind byte carrying AUTH's body
    let mut c = Client::raw(&server);
    c.send(1, &hello(MECHANISM));
    let mut f = auth(s.first()).encode(2);
    f[5] = 1;
    c.stream.write_all(&f).unwrap();
    let (_, r) = c.recv().unwrap();
    assert_eq!(code(&r), Some(ErrorCode::BAD_REQUEST));
    assert!(c.closed());
    wait_for(|| server.unauthenticated() == 0);
}

#[test]
fn auth_after_welcome_cannot_relogin_or_switch_user() {
    let (_d, server) = start(|_| {});
    let mut c = login(&server, "alice", PASSWORD).unwrap();
    let s = ClientSession::new("root", "whatever!", &nonce()).unwrap();
    c.send(7, &auth(s.first()));
    let (id, r) = c.recv().unwrap();
    assert_eq!((id, code(&r)), (7, Some(ErrorCode::BAD_REQUEST)));
    c.send(8, &Request::Ping);
    assert_eq!(c.recv().unwrap(), (8, Response::Pong));
}

// the client-final must answer this connection's server-first exactly
#[test]
fn tampered_client_finals_fail_over_tcp() {
    let (_d, server) = start(|_| {});
    let tamper: [fn(&str, &str) -> String; 5] = [
        // the client's nonce only
        |fin, cn| fin.replacen(&fin[7..fin.find(",p=").unwrap()], cn, 1),
        // nonce plus one more character
        |fin, _| fin.replacen(",p=", "x,p=", 1),
        // c= with an authzid
        |fin, _| fin.replacen("c=biws", "c=biwsYT1yb290LA==", 1),
        // the proof's last data character with its spare bits set
        |fin, _| {
            let mut b = fin.as_bytes().to_vec();
            let i = b.len() - 2;
            b[i] = if b[i] == b'A' { b'B' } else { b'A' };
            String::from_utf8(b).unwrap()
        },
        // an all-zero proof
        |fin, _| {
            format!(
                "{},p={}",
                &fin[..fin.find(",p=").unwrap()],
                "A".repeat(43) + "="
            )
        },
    ];
    for (i, t) in tamper.iter().enumerate() {
        let mut c = Client::raw(&server);
        c.send(1, &hello(MECHANISM));
        let cn = nonce();
        let mut s = ClientSession::new("alice", PASSWORD, &cn).unwrap();
        c.send(2, &auth(s.first()));
        let (_, r) = c.recv().unwrap();
        let Response::AuthReply { data } = r else {
            panic!("{r:?}")
        };
        let fin = s.respond(&data).unwrap();
        let bad = t(&fin, &cn);
        assert_ne!(bad, fin, "tamper {i} changed nothing");
        c.send(3, &auth(bad));
        let (_, r) = c.recv().unwrap();
        assert_eq!(code(&r), Some(ErrorCode::AUTH_FAILED), "tamper {i}");
        assert!(c.closed());
    }
}

// Deterministic mutation fuzz of both messages through the real state
// machine: never a panic, and only the exact genuine client-final logs in.
#[test]
fn mutated_scram_messages_never_authenticate_or_panic() {
    let u = users();
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let snonce = base64_encode(&[42u8; 24]);
    let cn = "fuzznonce000000000000";
    let mut client = ClientSession::new("alice", PASSWORD, cn).unwrap();
    let first = client.first();
    let (_, server_first) = ServerSession::start(&first, |n| u.lookup(n), &snonce).unwrap();
    let fin = client.respond(&server_first).unwrap();
    let alphabet = b"n,=r.pcbiwsA/+\xc3\xa9\x00ZAaz09";
    let mutate = |s: &str, next: &mut dyn FnMut() -> u64| -> String {
        let mut b = s.as_bytes().to_vec();
        for _ in 0..1 + next() % 3 {
            let at = (next() as usize) % (b.len() + 1);
            match next() % 4 {
                0 if at < b.len() => {
                    b.remove(at);
                }
                1 => b.insert(at, alphabet[(next() as usize) % alphabet.len()]),
                2 if at < b.len() => b[at] ^= 1 << (next() % 8),
                _ => b.truncate(at),
            }
        }
        String::from_utf8_lossy(&b).into_owned()
    };
    for _ in 0..3000 {
        let f = mutate(&first, &mut next);
        let _ = ServerSession::start(&f, |n| u.lookup(n), &snonce);
        let m = mutate(&fin, &mut next);
        let (session, _) = ServerSession::start(&first, |n| u.lookup(n), &snonce).unwrap();
        let ok = session.finish(&m).is_ok();
        assert_eq!(ok, m == fin, "mutated client-final {m:?} logged in");
    }
    // non-canonical base64 is not an alternative spelling of the proof
    let p = fin.rfind(",p=").unwrap() + 3;
    let proof = &fin[p..];
    assert_eq!(base64_decode(proof).unwrap().len(), 32);
    for c in b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/" {
        let mut alt = proof.as_bytes().to_vec();
        let i = alt.len() - 2;
        if alt[i] == *c {
            continue;
        }
        alt[i] = *c;
        let alt = format!("{}{}", &fin[..p], String::from_utf8(alt).unwrap());
        let (session, _) = ServerSession::start(&first, |n| u.lookup(n), &snonce).unwrap();
        assert!(session.finish(&alt).is_err());
    }
    // the genuine one still works, and the client checks the server's v=
    let (session, _) = ServerSession::start(&first, |n| u.lookup(n), &snonce).unwrap();
    let v = session.finish(&fin).unwrap();
    client.verify(&v).unwrap();
    assert!(client.verify("v=AAAA").is_err());
    assert!(client.verify("e=other-error").is_err());
}

#[test]
fn client_firsts_with_odd_names_and_nonces_are_refused() {
    let u = users();
    let sn = base64_encode(&[1u8; 24]);
    let r = "r=abcdefghijklmnopqrstuvwxyz";
    for bad in [
        String::new(),
        "n,,".into(),
        format!("n,,n=,{r}"),
        format!("n,,n=\u{e9}lice,{r}"),
        format!("n,,n=al=2Cice,{r}"),
        format!("n,,n=alice\0,{r}"),
        format!("n,,n=ALICE,{r},m=ext"),
        format!("y,,n=alice,{r}"),
        format!("p=tls-unique,,n=alice,{r}"),
        format!("n,a=root,n=alice,{r}"),
        format!("n,,n={},{r}", "a".repeat(65)),
        "n,,n=alice,r=short".into(),
        format!("n,,n=alice,r={}", "x".repeat(257)),
        "n,,n=alice,r=abcdefghijklmnopq\u{e9}rs".into(),
        format!("n,,{r},n=alice"),
        "n,,\u{e9}=alice,r=abcdefghijklmnopqrstuvwxyz".into(),
    ] {
        assert!(
            ServerSession::start(&bad, |n| u.lookup(n), &sn).is_err(),
            "{bad:?} accepted"
        );
    }
}

// ---- held up: DoS in the unauthenticated phase ----

// hanging up right after a wrong proof doesn't skip the one-second cost:
// the slot is held until the delay is over
#[test]
fn hanging_up_after_a_bad_proof_still_holds_the_slot() {
    let (_d, server) = start(|cfg| {
        cfg.max_unauthenticated = 4;
        cfg.max_unauthenticated_per_ip = 1;
    });
    let mut c = Client::raw(&server);
    c.send(1, &hello(MECHANISM));
    let mut s = ClientSession::new("alice", "wrong password", &nonce()).unwrap();
    c.send(2, &auth(s.first()));
    let (_, r) = c.recv().unwrap();
    let Response::AuthReply { data } = r else {
        panic!("{r:?}")
    };
    c.send(3, &auth(s.respond(&data).unwrap()));
    drop(c);
    let mut next = Client::raw(&server);
    let (_, r) = next.recv().unwrap();
    assert_eq!(code(&r), Some(ErrorCode::BUSY));
    wait_for(|| server.unauthenticated() == 0);
    login(&server, "alice", PASSWORD).unwrap();
}

#[test]
fn oversized_auth_frames_are_refused_before_allocation() {
    let (_d, server) = start(|_| {});
    // several rounds: a lost refusal is a matter of timing
    for len in [4097u32, 1 << 20, u32::MAX, 0, 5].repeat(5) {
        let mut c = Client::raw(&server);
        c.send(1, &hello(MECHANISM));
        let mut f = len.to_le_bytes().to_vec();
        f.extend([kind::AUTH, 0, 2, 0, 0, 0]);
        c.stream.write_all(&f).unwrap();
        let (_, r) = c.recv().unwrap();
        assert!(
            matches!(
                code(&r),
                Some(ErrorCode::TOO_LARGE) | Some(ErrorCode::BAD_FRAME)
            ),
            "len {len}: {r:?}"
        );
        assert!(c.closed());
    }
    // an AUTH body that lies about its string length
    let mut c = Client::raw(&server);
    c.send(1, &hello(MECHANISM));
    let mut body = 0xFFFF_FFF0u32.to_le_bytes().to_vec();
    body.extend(b"n,,n=alice");
    let mut f = ((6 + body.len()) as u32).to_le_bytes().to_vec();
    f.extend([kind::AUTH, 0, 2, 0, 0, 0]);
    f.extend(body);
    c.stream.write_all(&f).unwrap();
    let (_, r) = c.recv().unwrap();
    assert!(code(&r).is_some(), "{r:?}");
    assert!(c.closed());
    wait_for(|| server.unauthenticated() == 0);
}

// slowloris: one byte at a time doesn't stretch the handshake deadline
#[test]
fn a_dribbled_login_is_cut_off_at_the_handshake_deadline() {
    let (_d, server) = start(|cfg| cfg.handshake_timeout = Duration::from_millis(400));
    let mut c = Client::raw(&server);
    let s = ClientSession::new("alice", PASSWORD, &nonce()).unwrap();
    let mut bytes = hello(MECHANISM).encode(1);
    bytes.extend(auth(s.first()).encode(2));
    let t = Instant::now();
    for b in bytes {
        if c.stream.write_all(&[b]).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
        if t.elapsed() > Duration::from_secs(3) {
            break;
        }
    }
    wait_for(|| server.unauthenticated() == 0);
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
}

// connections asleep in the failure delay don't stall shutdown
#[test]
fn shutdown_during_failure_delays_is_prompt() {
    let (_d, server) = start(|_| {});
    let mut held = Vec::new();
    for _ in 0..8 {
        let mut c = Client::raw(&server);
        c.send(1, &hello(MECHANISM));
        c.send(2, &auth("garbage".into()));
        held.push(c);
    }
    wait_for(|| server.unauthenticated() == 8);
    let t = Instant::now();
    server.shutdown();
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    assert_eq!(server.unauthenticated(), 0);
}

// ---- held up: the users file ----

#[cfg(unix)]
#[test]
fn users_file_permissions_symlinks_and_size() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let d = TestDir::new();
    let env = env();
    let real = d.0.join("real");
    let mut f = UsersFile::new(&env, MIN_ITERATIONS).unwrap();
    f.set_password(&env, "alice", PASSWORD).unwrap();
    f.save(&env, &real).unwrap();
    assert_eq!(
        std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // a private link to a readable file: the target's mode counts
    let link = d.0.join("link");
    symlink(&real, &link).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(UsersFile::load(&env, &link).is_err());
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = std::fs::read(&real).unwrap();
    // saving through a link replaces the link, never writes through it
    let decoy = d.0.join("decoy");
    std::fs::write(&decoy, b"do not touch").unwrap();
    std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o600)).unwrap();
    let planted = d.0.join("planted");
    symlink(&decoy, &planted).unwrap();
    f.save(&env, &planted).unwrap();
    assert_eq!(std::fs::read(&decoy).unwrap(), b"do not touch");
    assert!(!std::fs::symlink_metadata(&planted)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read(&real).unwrap(), before);
    // over 16 MiB, not UTF-8, a dangling path
    let big = d.0.join("big");
    let mut text = f.to_text();
    text.push_str(&"#".repeat((16 << 20) + 1));
    std::fs::write(&big, text).unwrap();
    std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(UsersFile::load(&env, &big).is_err());
    let bin = d.0.join("bin");
    std::fs::write(&bin, [0xff, 0xfe, b'\n']).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(UsersFile::load(&env, &bin).is_err());
    assert!(UsersFile::load(&env, Path::new("/nonexistent/ydb-users")).is_err());
    // a line of a million colons, and a user line with a 1 MiB salt
    let weird = d.0.join("weird");
    let header: String = f
        .to_text()
        .lines()
        .filter(|l| l.starts_with('#'))
        .map(|l| format!("{l}\n"))
        .collect();
    for line in [
        ":".repeat(1 << 20),
        format!(
            "bob:{}:{MIN_ITERATIONS}:AAAA:AAAA",
            base64_encode(&vec![0u8; 3 << 18])
        ),
    ] {
        std::fs::write(&weird, format!("{header}{line}\n")).unwrap();
        std::fs::set_permissions(&weird, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(UsersFile::load(&env, &weird).is_err());
    }
}
