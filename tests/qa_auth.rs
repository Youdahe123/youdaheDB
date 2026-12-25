// QA (#117): SCRAM-SHA-256 logins under load and at shutdown, the users file
// through the binary, the new config keys, and the no-auth path unchanged.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Barrier};
use std::time::{Duration, Instant};

use youdaheDB::config::Config;
use youdaheDB::env::{std_env, EnvRef, EnvStream};
use youdaheDB::scram::{ClientSession, MECHANISM, MIN_ITERATIONS};
use youdaheDB::server::{Server, ServerConfig, AUTH_FAILURE_DELAY};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::{self, ErrorCode, Request, Response, MAX_RESPONSE_FRAME};
use youdaheDB::Engine;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> TestDir {
        let p = std::env::temp_dir().join(format!(
            "ydb-qa-auth-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TestDir(p)
    }
    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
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

fn users_with(list: &[(&str, &str)]) -> Arc<UsersFile> {
    let env = env();
    let mut u = UsersFile::new(&env, MIN_ITERATIONS).unwrap();
    for (n, p) in list {
        u.set_password(&env, n, p).unwrap();
    }
    Arc::new(u)
}

fn start_with(
    users: Option<Arc<UsersFile>>,
    tweak: impl FnOnce(&mut ServerConfig),
) -> (TestDir, Server) {
    let dir = TestDir::new();
    let engine = Engine::open(&dir.path("db")).unwrap();
    let mut cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        users,
        ..ServerConfig::default()
    };
    tweak(&mut cfg);
    let server = Server::start(engine, &env(), cfg).unwrap();
    (dir, server)
}

struct Client {
    stream: Box<dyn EnvStream>,
    next_id: u32,
}

impl Client {
    fn connect(addr: SocketAddr) -> io::Result<Client> {
        let stream = env().connect(addr, Duration::from_secs(2))?;
        stream.set_read_timeout(Some(Duration::from_secs(15)))?;
        Ok(Client { stream, next_id: 1 })
    }
    fn send(&mut self, req: &Request) -> io::Result<u32> {
        let id = self.next_id;
        self.next_id += 1;
        self.stream.write_all(&req.encode(id))?;
        Ok(id)
    }
    fn recv(&mut self) -> io::Result<(u32, Response)> {
        let f = wire::read_frame(&mut self.stream, MAX_RESPONSE_FRAME)?;
        Ok((f.id, Response::decode(f.kind, &f.body)?))
    }
    fn call(&mut self, req: &Request) -> io::Result<Response> {
        let id = self.send(req)?;
        let (got, r) = self.recv()?;
        assert_eq!(got, id, "{r:?}");
        Ok(r)
    }
    // true once the server has closed the connection
    fn closed(&mut self) -> bool {
        let mut buf = [0u8; 256];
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
    format!("qanonce{:020}", NEXT.fetch_add(1, Ordering::SeqCst))
}

fn auth(data: String) -> Request {
    Request::Auth { data }
}

fn auth_failed() -> Response {
    Response::Error {
        code: ErrorCode::AUTH_FAILED,
        message: "authentication failed".into(),
    }
}

#[derive(Debug)]
enum Login {
    Refused(Response),
    Io(io::Error),
}

// a full login; never panics on IO, so it can race a shutdown
fn login(addr: SocketAddr, user: &str, password: &str) -> Result<Client, Login> {
    let mut c = Client::connect(addr).map_err(Login::Io)?;
    let hello_id = c.send(&hello(MECHANISM)).map_err(Login::Io)?;
    let mut s = ClientSession::new(user, password, &nonce()).unwrap();
    let r = c.call(&auth(s.first())).map_err(Login::Io)?;
    let Response::AuthReply { data } = r else {
        return Err(Login::Refused(r));
    };
    let fin = s.respond(&data).unwrap();
    let r = c.call(&auth(fin)).map_err(Login::Io)?;
    let Response::AuthReply { data } = r else {
        return Err(Login::Refused(r));
    };
    s.verify(&data).expect("server signature verifies");
    let (id, w) = c.recv().map_err(Login::Io)?;
    assert_eq!(id, hello_id);
    assert!(matches!(w, Response::Welcome { .. }), "{w:?}");
    Ok(c)
}

fn refused(r: Result<Client, Login>) -> Response {
    match r {
        Ok(_) => panic!("login should have failed"),
        Err(Login::Refused(r)) => r,
        Err(Login::Io(e)) => panic!("io error instead of an answer: {e}"),
    }
}

fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !cond() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// runs `f` on a thread; fails the test if it takes longer than `limit`
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit)
        .unwrap_or_else(|_| panic!("did not finish within {limit:?}"))
}

// ---- many logins at once ----

#[test]
fn many_concurrent_logins_right_and_wrong() {
    let users = users_with(&[
        ("alice", PASSWORD),
        ("bob", "battery staple"),
        ("carol", "carol's password"),
    ]);
    let (_d, server) = start_with(Some(users), |c| {
        c.max_unauthenticated = 128;
        c.max_unauthenticated_per_ip = 128;
    });
    let addr = server.local_addr();
    const N: usize = 96;
    let barrier = Arc::new(Barrier::new(N));
    let threads: Vec<_> = (0..N)
        .map(|i| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let (user, pw, good) = match i % 6 {
                    0 => ("alice", PASSWORD, true),
                    1 => ("bob", "battery staple", true),
                    2 => ("carol", "carol's password", true),
                    3 => ("alice", "battery staple", false), // someone else's
                    4 => ("mallory", PASSWORD, false),       // unknown
                    _ => ("bob", "battery stapl", false),    // near miss
                };
                barrier.wait();
                let r = login(addr, user, pw);
                if good {
                    let mut c = r.unwrap_or_else(|e| panic!("{i} {user}: {e:?}"));
                    let key = format!("k{i}");
                    let put = Request::Put {
                        key: key.clone(),
                        value: format!("{user}-{i}"),
                    };
                    assert_eq!(c.call(&put).unwrap(), Response::Ok);
                    assert_eq!(
                        c.call(&Request::Get { key }).unwrap(),
                        Response::Value(Some(format!("{user}-{i}")))
                    );
                } else {
                    assert_eq!(refused(r), auth_failed(), "{i} {user}");
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    wait_for("every login slot back", || server.unauthenticated() == 0);
    // the failures didn't wedge anything
    let mut c = login(addr, "carol", "carol's password").unwrap();
    assert_eq!(c.call(&Request::Ping).unwrap(), Response::Pong);
}

// the 1 s delays of concurrent failures overlap; they don't queue
#[test]
fn concurrent_failures_are_delayed_in_parallel() {
    let (_d, server) = start_with(Some(users_with(&[("alice", PASSWORD)])), |c| {
        c.max_unauthenticated = 64;
        c.max_unauthenticated_per_ip = 64;
    });
    let addr = server.local_addr();
    let t = Instant::now();
    let threads: Vec<_> = (0..32)
        .map(|_| std::thread::spawn(move || refused(login(addr, "alice", "wrong password"))))
        .collect();
    for th in threads {
        assert_eq!(th.join().unwrap(), auth_failed());
    }
    let took = t.elapsed();
    assert!(took >= AUTH_FAILURE_DELAY, "{took:?}");
    assert!(took < AUTH_FAILURE_DELAY * 8, "32 failures took {took:?}");
}

// ---- shutdown ----

#[test]
fn shutdown_with_logins_sleeping_in_the_failure_delay() {
    let (_d, server) = start_with(Some(users_with(&[("alice", PASSWORD)])), |c| {
        c.max_unauthenticated = 64;
        c.max_unauthenticated_per_ip = 64;
    });
    let addr = server.local_addr();
    let mut clients = Vec::new();
    // 16 logins up to server-first, their wrong client-finals held back
    let mut finals = Vec::new();
    for _ in 0..16 {
        let mut c = Client::connect(addr).unwrap();
        c.send(&hello(MECHANISM)).unwrap();
        let mut s = ClientSession::new("alice", "wrong password", &nonce()).unwrap();
        let Response::AuthReply { data } = c.call(&auth(s.first())).unwrap() else {
            panic!()
        };
        finals.push(s.respond(&data).unwrap());
        clients.push(c);
    }
    // some stuck at every other step
    for step in 0..3 {
        let mut c = Client::connect(addr).unwrap();
        if step >= 1 {
            c.send(&hello(MECHANISM)).unwrap();
        }
        if step >= 2 {
            let s = ClientSession::new("alice", PASSWORD, &nonce()).unwrap();
            c.call(&auth(s.first())).unwrap();
        }
        clients.push(c);
    }
    // a logged-in client too
    let mut ok = login(addr, "alice", PASSWORD).unwrap();
    assert_eq!(ok.call(&Request::Ping).unwrap(), Response::Pong);
    clients.push(ok);
    // now the wrong finals: each server thread goes to sleep for 1 s
    for (c, f) in clients.iter_mut().zip(finals) {
        c.send(&auth(f)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(server.connections(), 20);
    assert_eq!(server.unauthenticated(), 19);

    let server = Arc::new(server);
    let s = server.clone();
    let took = within(Duration::from_secs(10), move || {
        let t = Instant::now();
        s.shutdown();
        t.elapsed()
    });
    assert!(took < Duration::from_secs(4), "shutdown took {took:?}");
    assert_eq!(server.connections(), 0);
    assert_eq!(server.unauthenticated(), 0);
    for (i, mut c) in clients.into_iter().enumerate() {
        assert!(within(Duration::from_secs(5), move || c.closed()), "{i}");
    }
    // nothing listens any more
    assert!(Client::connect(addr)
        .and_then(|mut c| c.call(&Request::Ping))
        .is_err());
}

#[test]
fn logins_racing_a_shutdown_never_hang() {
    let (_d, server) = start_with(Some(users_with(&[("alice", PASSWORD)])), |c| {
        c.max_unauthenticated = 64;
        c.max_unauthenticated_per_ip = 64;
    });
    let addr = server.local_addr();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let threads: Vec<_> = (0..12)
        .map(|i| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut n = 0;
                while !stop.load(Ordering::SeqCst) {
                    let pw = if i % 2 == 0 {
                        PASSWORD
                    } else {
                        "wrong password"
                    };
                    match login(addr, "alice", pw) {
                        Ok(_) => assert_eq!(i % 2, 0),
                        Err(Login::Refused(r)) => assert!(
                            matches!(
                                &r,
                                Response::Error { code, .. }
                                    if *code == ErrorCode::AUTH_FAILED
                                        || *code == ErrorCode::SHUTTING_DOWN
                                        || *code == ErrorCode::BUSY
                            ),
                            "{r:?}"
                        ),
                        Err(Login::Io(_)) => {}
                    }
                    n += 1;
                }
                n
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(1500));
    let server = Arc::new(server);
    let s = server.clone();
    let took = within(Duration::from_secs(10), move || {
        let t = Instant::now();
        s.shutdown();
        t.elapsed()
    });
    stop.store(true, Ordering::SeqCst);
    assert!(took < Duration::from_secs(4), "shutdown took {took:?}");
    let total: usize = within(Duration::from_secs(30), move || {
        threads.into_iter().map(|t| t.join().unwrap()).sum()
    });
    assert!(total > 0);
    assert_eq!(server.unauthenticated(), 0);
}

// ---- NONE, unchanged ----

#[test]
fn without_users_none_works_and_no_login_caps_apply() {
    // caps of 1 that would bite if they applied without users
    let (_d, server) = start_with(None, |c| {
        c.max_unauthenticated = 1;
        c.max_unauthenticated_per_ip = 1;
    });
    let addr = server.local_addr();
    let mut idle: Vec<Client> = (0..10).map(|_| Client::connect(addr).unwrap()).collect();
    wait_for("idle connections admitted", || server.connections() == 10);
    assert_eq!(server.unauthenticated(), 0);
    let mut c = Client::connect(addr).unwrap();
    assert!(matches!(
        c.call(&hello("NONE")).unwrap(),
        Response::Welcome { version: 1, .. }
    ));
    let put = Request::Put {
        key: "k".into(),
        value: "v".into(),
    };
    assert_eq!(c.call(&put).unwrap(), Response::Ok);
    assert_eq!(
        c.call(&Request::Get { key: "k".into() }).unwrap(),
        Response::Value(Some("v".into()))
    );
    // AUTH after Welcome is a plain bad request, the connection lives on
    let r = c
        .call(&auth("n,,n=alice,r=abcdefghijklmnopqrstu".into()))
        .unwrap();
    assert!(
        matches!(&r, Response::Error { code, .. } if *code == ErrorCode::BAD_REQUEST),
        "{r:?}"
    );
    assert_eq!(c.call(&Request::Ping).unwrap(), Response::Pong);
    // idle ones still get their handshake
    for c in &mut idle {
        assert!(matches!(
            c.call(&hello("NONE")).unwrap(),
            Response::Welcome { .. }
        ));
    }
    // AUTH as the very first frame without users: refused, not a login
    let mut c = Client::connect(addr).unwrap();
    let r = c
        .call(&auth("n,,n=alice,r=abcdefghijklmnopqrstu".into()))
        .unwrap();
    assert!(matches!(r, Response::Error { .. }), "{r:?}");
    assert!(c.closed());
}

#[test]
fn none_and_scram_servers_side_by_side() {
    let (_a, open) = start_with(None, |_| {});
    let (_b, locked) = start_with(Some(users_with(&[("alice", PASSWORD)])), |_| {});
    let (oa, la) = (open.local_addr(), locked.local_addr());
    let threads: Vec<_> = (0..16)
        .map(|i| {
            std::thread::spawn(move || {
                if i % 2 == 0 {
                    let mut c = Client::connect(oa).unwrap();
                    assert!(matches!(
                        c.call(&hello("NONE")).unwrap(),
                        Response::Welcome { .. }
                    ));
                    // SCRAM to the open server is refused
                    let mut c = Client::connect(oa).unwrap();
                    let r = c.call(&hello(MECHANISM)).unwrap();
                    assert!(
                        matches!(&r, Response::Error { code, message }
                            if *code == ErrorCode::AUTH_FAILED && message.contains("NONE")),
                        "{r:?}"
                    );
                } else {
                    let mut c = login(la, "alice", PASSWORD).unwrap();
                    assert_eq!(c.call(&Request::Ping).unwrap(), Response::Pong);
                    // NONE to the locked server is refused
                    let mut c = Client::connect(la).unwrap();
                    let r = c.call(&hello("NONE")).unwrap();
                    assert!(
                        matches!(&r, Response::Error { code, .. } if *code == ErrorCode::AUTH_FAILED),
                        "{r:?}"
                    );
                    assert!(c.closed());
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(open.unauthenticated(), 0);
    wait_for("locked server's slots back", || {
        locked.unauthenticated() == 0
    });
}

// ---- the binary ----

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
}

fn run_with_stdin(args: &[&str], stdin: &[u8]) -> Output {
    let mut child = bin()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // a refused command may exit before reading stdin: a broken pipe is fine
    let _ = child.stdin.take().unwrap().write_all(stdin);
    child.wait_with_output().unwrap()
}

fn add_user(file: &str, name: &str, password: &str, extra: &[&str]) -> Output {
    let mut args = vec!["--users-file", file, "--add-user", name];
    args.extend_from_slice(extra);
    run_with_stdin(&args, format!("{password}\n").as_bytes())
}

fn ok_out(out: &Output) -> String {
    assert!(
        out.status.success(),
        "exit {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn err_out(out: &Output) -> String {
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout {}",
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn secret_line(file: &str) -> String {
    std::fs::read_to_string(file)
        .unwrap()
        .lines()
        .find(|l| l.starts_with("#! secret="))
        .unwrap()
        .to_string()
}

fn user_line(file: &str, name: &str) -> Option<String> {
    std::fs::read_to_string(file)
        .unwrap()
        .lines()
        .find(|l| l.split(':').next() == Some(name))
        .map(str::to_string)
}

#[test]
fn odd_but_valid_names_and_passwords_round_trip_through_the_binary() {
    let d = TestDir::new();
    let f = d.path("users");
    let long_pw: String = (0..1024).map(|i| (b' ' + (i % 95) as u8) as char).collect();
    let long_name = "n".repeat(64);
    let cases: Vec<(String, String)> = vec![
        ("alice".into(), "        ".into()), // 8 spaces, the shortest
        ("a.b_c-d".into(), " leading and trailing  ".into()),
        ("_".into(), "p@$$:w0rd#!\\\"'`~{}[]|<>?,./;=".into()),
        (".".into(), "n=bob,r=xyz,p=abc==".into()), // looks like SCRAM
        ("..".into(), "#! secret=not-a-header".into()),
        ("0".into(), "a:b:4096:c:d".into()), // looks like a user line
        ("A.".into(), long_pw.clone()),
        (long_name.clone(), "exactly8".into()),
    ];
    for (i, (name, pw)) in cases.iter().enumerate() {
        let extra: &[&str] = if i == 0 {
            &["--iterations", "4096"]
        } else {
            &[]
        };
        let out = ok_out(&add_user(&f, name, pw, extra));
        assert!(out.contains(&format!("added user {name}")), "{out}");
    }
    // no trailing newline on stdin, and CRLF, are both just the password
    ok_out(&run_with_stdin(
        &["--users-file", &f, "--add-user", "nonl"],
        b"no newline here",
    ));
    ok_out(&run_with_stdin(
        &["--users-file", &f, "--add-user", "crlf"],
        b"windows line\r\nignored second line\n",
    ));

    let users = UsersFile::load(&env(), PathBuf::from(&f).as_path()).unwrap();
    assert_eq!(users.len(), cases.len() + 2);
    let (_d, server) = start_with(Some(Arc::new(users)), |_| {});
    let addr = server.local_addr();
    for (name, pw) in &cases {
        let mut c = login(addr, name, pw).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(c.call(&Request::Ping).unwrap(), Response::Pong);
    }
    login(addr, "nonl", "no newline here").unwrap();
    login(addr, "crlf", "windows line").unwrap();
    // whitespace is part of the password: trimmed variants fail
    assert_eq!(
        refused(login(addr, "a.b_c-d", "leading and trailing")),
        auth_failed()
    );
    assert_eq!(refused(login(addr, "A.", &long_pw[..1023])), auth_failed());

    // out of range is refused and changes nothing
    let before = std::fs::read_to_string(&f).unwrap();
    let too_long: String = "x".repeat(1025);
    for (name, pw) in [
        ("bad", too_long.as_str()),
        ("bad", "seven77"),
        ("bad", "tab\there!"),
        ("bad", "pässwörd!"),
        (&"n".repeat(65) as &str, PASSWORD),
        ("a/b", PASSWORD),
        ("a:b", PASSWORD),
    ] {
        err_out(&add_user(&f, name, pw, &[]));
    }
    assert_eq!(std::fs::read_to_string(&f).unwrap(), before);
    let left: Vec<String> = std::fs::read_dir(&d.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "users" && n != "users.lock")
        .collect();
    assert!(left.is_empty(), "temp files left: {left:?}");
}

// valid names may begin with '-'; the binary should be able to add and
// remove every name the users file accepts
#[test]
fn names_starting_with_a_dash_are_not_names() {
    // they'd read as flags, so the name rule refuses them everywhere
    let d = TestDir::new();
    let f = d.path("users");
    ok_out(&add_user(&f, "alice", PASSWORD, &["--iterations", "4096"]));
    for name in ["-", "-bob", "--x"] {
        let out = add_user(&f, name, PASSWORD, &[]);
        assert_eq!(out.status.code(), Some(2), "{name}");
        assert!(!youdaheDB::scram::valid_name(name), "{name}");
    }
    assert!(youdaheDB::scram::valid_name("bob-"));
}

fn first_salt(addr: SocketAddr, user: &str) -> String {
    let mut c = Client::connect(addr).unwrap();
    c.send(&hello(MECHANISM)).unwrap();
    let s = ClientSession::new(user, "whatever!", &nonce()).unwrap();
    match c.call(&auth(s.first())).unwrap() {
        Response::AuthReply { data } => data
            .split(',')
            .find_map(|p| p.strip_prefix("s=").map(str::to_string))
            .unwrap(),
        r => panic!("{r:?}"),
    }
}

fn salts(file: &str, names: &[&str]) -> Vec<String> {
    let users = UsersFile::load(&env(), PathBuf::from(file).as_path()).unwrap();
    let (_d, server) = start_with(Some(Arc::new(users)), |_| {});
    names
        .iter()
        .map(|n| first_salt(server.local_addr(), n))
        .collect()
}

#[test]
fn editing_an_existing_file_keeps_its_secret() {
    let d = TestDir::new();
    let f = d.path("users");
    ok_out(&add_user(&f, "alice", PASSWORD, &["--iterations", "4096"]));
    let secret = secret_line(&f);
    let alice = user_line(&f, "alice").unwrap();
    let before = salts(&f, &["mallory", "eve", "alice"]);

    ok_out(&add_user(&f, "bob", "battery staple", &[]));
    assert_eq!(secret_line(&f), secret);
    assert_eq!(user_line(&f, "alice").unwrap(), alice, "alice untouched");
    // same --iterations as the file is fine
    ok_out(&add_user(
        &f,
        "carol",
        "carol's pw",
        &["--iterations", "4096"],
    ));
    ok_out(&add_user(&f, "bob", "another staple", &[]));
    ok_out(
        &bin()
            .args(["--users-file", &f, "--remove-user", "carol"])
            .output()
            .unwrap(),
    );
    // a failed edit doesn't touch it either
    err_out(&add_user(&f, "dave", "short", &[]));
    err_out(
        &bin()
            .args(["--users-file", &f, "--remove-user", "nobody"])
            .output()
            .unwrap(),
    );
    assert_eq!(secret_line(&f), secret);
    assert_eq!(user_line(&f, "alice").unwrap(), alice);
    assert!(user_line(&f, "carol").is_none());

    // unknown users' salts survive the edits and a restart
    let after = salts(&f, &["mallory", "eve", "alice"]);
    assert_eq!(before, after);
    assert_ne!(after[0], after[1], "different names, different salts");
    // a brand-new file gets a different secret, so different fake salts
    let g = d.path("users2");
    ok_out(&add_user(&g, "alice", PASSWORD, &["--iterations", "4096"]));
    assert_ne!(secret_line(&g), secret);
    assert_ne!(salts(&g, &["mallory"])[0], before[0]);
}

// ---- config keys ----

#[test]
fn config_keys_via_file_flag_and_print_config() {
    let d = TestDir::new();
    let users = d.path("users file with spaces");
    let toml = users.replace('\\', "\\\\"); // as a TOML string
    let cfg = d.path("c.toml");
    std::fs::write(
        &cfg,
        format!(
            "[server]\nusers_file = \"{toml}\"\nmax_unauthenticated = 10\n\
             max_unauthenticated_per_ip = 3\n"
        ),
    )
    .unwrap();
    let out = ok_out(
        &bin()
            .args(["--print-config", "--config", &cfg])
            .output()
            .unwrap(),
    );
    assert!(out.contains(&format!("users_file = \"{toml}\"")), "{out}");
    assert!(out.contains("max_unauthenticated = 10\n"), "{out}");
    assert!(out.contains("max_unauthenticated_per_ip = 3\n"), "{out}");
    // the flag beats the file, wherever it sits
    let other = d.path("other");
    let out = ok_out(
        &bin()
            .args(["--print-config", "--users-file", &other, "--config", &cfg])
            .output()
            .unwrap(),
    );
    assert!(
        out.contains(&format!("users_file = \"{}\"", other.replace('\\', "\\\\"))),
        "{out}"
    );
    assert!(out.contains("max_unauthenticated = 10\n"));
    // printed config parses back to the same thing
    let reparsed = Config::parse(&out, "printed").unwrap();
    assert_eq!(reparsed.server.users_file, other);
    assert_eq!(reparsed.server.max_unauthenticated, 10);
    assert_eq!(reparsed.server.max_unauthenticated_per_ip, 3);
    assert_eq!(reparsed.to_toml(), out);
    // defaults
    let out = ok_out(&bin().args(["--print-config"]).output().unwrap());
    assert!(out.contains("users_file = \"\"\n"), "{out}");
    assert!(out.contains("max_unauthenticated = 64\n"));
    assert!(out.contains("max_unauthenticated_per_ip = 8\n"));
    // the users file isn't read for --print-config (it doesn't exist here)
    assert!(!PathBuf::from(&users).exists());

    // ranges
    for (k, v) in [
        ("max_unauthenticated", "0"),
        ("max_unauthenticated", "8193"),
        ("max_unauthenticated_per_ip", "0"),
        ("max_unauthenticated_per_ip", "8193"),
        ("max_unauthenticated", "\"64\""),
        ("users_file", "64"),
    ] {
        std::fs::write(&cfg, format!("[server]\n{k} = {v}\n")).unwrap();
        let e = err_out(
            &bin()
                .args(["--print-config", "--config", &cfg])
                .output()
                .unwrap(),
        );
        assert!(e.contains(k), "{k}={v}: {e}");
    }
    // a control character in the path
    let c = Config::parse("[server]\nusers_file = \"a\\u0001b\"\n", "t");
    assert!(
        c.is_err() || c.unwrap().validate().is_err(),
        "control character accepted"
    );
    // the values reach ServerConfig
    let c = Config::parse(
        "[server]\nmax_unauthenticated = 5\nmax_unauthenticated_per_ip = 2\n",
        "t",
    )
    .unwrap();
    let sc = c.server_config().unwrap();
    assert_eq!(
        (sc.max_unauthenticated, sc.max_unauthenticated_per_ip),
        (5, 2)
    );
    assert!(sc.users.is_none());
    assert!(c.load_users(&env()).unwrap().is_none());
}

#[test]
fn add_user_takes_the_path_from_the_config_file() {
    let d = TestDir::new();
    let users = d.path("users");
    let toml = users.replace('\\', "\\\\"); // as a TOML string
    let cfg = d.path("c.toml");
    std::fs::write(&cfg, format!("[server]\nusers_file = \"{toml}\"\n")).unwrap();
    ok_out(&run_with_stdin(
        &[
            "--config",
            &cfg,
            "--add-user",
            "alice",
            "--iterations",
            "4096",
        ],
        format!("{PASSWORD}\n").as_bytes(),
    ));
    let c = Config::parse(&std::fs::read_to_string(&cfg).unwrap(), "c").unwrap();
    let u = c.load_users(&env()).unwrap().unwrap();
    assert!(u.contains("alice"));
    // without any users file it's a usage error
    let e = err_out(&run_with_stdin(&["--add-user", "alice"], b"whatever pw\n"));
    assert!(e.contains("--users-file"), "{e}");
    // --print-config doesn't combine with an edit
    err_out(&run_with_stdin(
        &[
            "--print-config",
            "--users-file",
            &users,
            "--add-user",
            "bob",
        ],
        b"whatever pw\n",
    ));
    assert!(!UsersFile::load(&env(), PathBuf::from(&users).as_path())
        .unwrap()
        .contains("bob"));
}

// A server process started from the binary with a users file. Killed on drop.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_binary_serves_logins_from_its_users_file() {
    let d = TestDir::new();
    let users = d.path("users");
    ok_out(&add_user(
        &users,
        "a.b",
        " sp ace:#pw ",
        &["--iterations", "4096"],
    ));
    let data = d.path("data");
    let mut p = Proc(
        bin()
            .args([
                "--users-file",
                &users,
                "--dir",
                &data,
                "--listen",
                "127.0.0.1:0",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let stdout = p.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let serving = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    let addr: SocketAddr = serving
        .rsplit(" on ")
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("{serving}: {e}"));
    let note = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(note.contains("SCRAM-SHA-256"), "{note}");

    let mut c = login(addr, "a.b", " sp ace:#pw ").unwrap();
    let put = Request::Put {
        key: "k".into(),
        value: "v".into(),
    };
    assert_eq!(c.call(&put).unwrap(), Response::Ok);
    assert_eq!(refused(login(addr, "a.b", "sp ace:#pw")), auth_failed());
    let mut n = Client::connect(addr).unwrap();
    assert!(matches!(
        n.call(&hello("NONE")).unwrap(),
        Response::Error {
            code: ErrorCode::AUTH_FAILED,
            ..
        }
    ));
    drop(p);
}

// the error for a missing users file should name the file
#[test]
fn a_missing_users_file_is_refused_naming_it() {
    let d = TestDir::new();
    // a missing users file is refused before the data dir is made
    let data = d.path("data");
    let e = err_out(
        &bin()
            .args([
                "--users-file",
                &d.path("missing"),
                "--dir",
                &data,
                "--listen",
                "127.0.0.1:0",
            ])
            .output()
            .unwrap(),
    );
    assert!(e.contains("missing"), "{e}");
    assert!(!PathBuf::from(&data).exists());
}
