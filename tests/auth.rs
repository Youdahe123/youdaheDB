// #117: SCRAM-SHA-256 logins over TCP, the unauthenticated caps, the users
// file and the binary's --add-user / --remove-user.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use youdaheDB::env::{std_env, EnvRef, EnvStream, StdEnv};
use youdaheDB::log::Level;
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
            "ydb-auth-{}-{}",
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

    fn call(&mut self, req: &Request) -> (u32, Response) {
        let id = self.send(req);
        let (got, resp) = self.recv().unwrap();
        (id, got_check(id, got, resp))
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

fn got_check(id: u32, got: u32, resp: Response) -> Response {
    assert_eq!(got, id, "reply id must match the request's: {resp:?}");
    resp
}

fn hello(mech: &str) -> Request {
    Request::Hello {
        min_version: 1,
        max_version: 1,
        capabilities: 0,
        mechanism: mech.into(),
    }
}

fn nonce(n: u64) -> String {
    format!("testnonce{n:016}")
}

fn auth(data: String) -> Request {
    Request::Auth { data }
}

/// A full login. Ok(client) after a verified Welcome, Err(the error) else.
fn login(server: &Server, user: &str, password: &str) -> Result<Client, Response> {
    let mut c = Client::raw(server);
    let hello_id = c.send(&hello(MECHANISM));
    let mut s =
        ClientSession::new(user, password, &nonce(NEXT.fetch_add(1, Ordering::SeqCst))).unwrap();
    let (_, first) = c.call(&auth(s.first()));
    let Response::AuthReply { data } = first else {
        return Err(first);
    };
    let fin = s.respond(&data).unwrap();
    let (_, last) = c.call(&auth(fin));
    let Response::AuthReply { data } = last else {
        return Err(last);
    };
    s.verify(&data).expect("server signature");
    let (id, welcome) = c.recv().unwrap();
    assert_eq!(id, hello_id, "Welcome answers the Hello");
    assert!(matches!(welcome, Response::Welcome { .. }), "{welcome:?}");
    Ok(c)
}

fn auth_failed() -> Response {
    Response::Error {
        code: ErrorCode::AUTH_FAILED,
        message: "authentication failed".into(),
    }
}

#[test]
fn a_user_logs_in_and_uses_the_database() {
    let (_d, server) = start(|_| {});
    let mut c = login(&server, "alice", PASSWORD).unwrap();
    let put = Request::Put {
        key: "k".into(),
        value: "v".into(),
    };
    assert_eq!(c.call(&put).1, Response::Ok);
    assert_eq!(
        c.call(&Request::Get { key: "k".into() }).1,
        Response::Value(Some("v".into()))
    );
    assert_eq!(server.unauthenticated(), 0);
    // Auth after Welcome is a bad request, not a second login
    let (_, r) = c.call(&auth("n,,n=alice,r=xxxxxxxxxxxxxxxxxxxx".into()));
    assert!(
        matches!(
            r,
            Response::Error {
                code: ErrorCode::BAD_REQUEST,
                ..
            }
        ),
        "{r:?}"
    );
    assert_eq!(c.call(&Request::Ping).1, Response::Pong);
}

#[test]
fn wrong_password_and_unknown_user_get_the_same_late_answer() {
    let (_d, server) = start(|_| {});
    let t = Instant::now();
    let wrong = login(&server, "alice", "not the password").err().unwrap();
    let took_wrong = t.elapsed();
    let t = Instant::now();
    let unknown = login(&server, "mallory", PASSWORD).err().unwrap();
    let took_unknown = t.elapsed();
    assert_eq!(wrong, auth_failed());
    assert_eq!(unknown, wrong);
    for took in [took_wrong, took_unknown] {
        assert!(took >= AUTH_FAILURE_DELAY, "answered in {took:?}");
    }
}

// #47: setting a password, logging in and failing to log in, all on one
// environment logging everything, never write a password to the log
#[test]
fn passwords_never_reach_the_log() {
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);
    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let out = Captured::default();
    let env: EnvRef = Arc::new(StdEnv::new());
    env.logger().set_writer(Box::new(out.clone()));
    env.logger().set_level(Level::Debug);

    let dir = TestDir::new();
    let mut users = UsersFile::new(&env, MIN_ITERATIONS).unwrap();
    users.set_password(&env, "alice", PASSWORD).unwrap();
    let engine = Engine::open_with_env(&env, dir.0.join("db").to_str().unwrap()).unwrap();
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        users: Some(Arc::new(users)),
        ..ServerConfig::default()
    };
    let server = Server::start(engine, &env, cfg).unwrap();
    let mut c = login(&server, "alice", PASSWORD).unwrap();
    let put = Request::Put {
        key: "k".into(),
        value: "v".into(),
    };
    assert_eq!(c.call(&put).1, Response::Ok);
    let wrong = "not the password";
    assert_eq!(login(&server, "alice", wrong).err(), Some(auth_failed()));
    drop(c);
    drop(server);

    let log = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    for password in [PASSWORD, wrong] {
        assert!(!log.contains(password), "{password:?} in the log:\n{log}");
    }
}

#[test]
fn an_unknown_users_salt_and_iterations_match_the_files() {
    let (_d, server) = start(|_| {});
    let first = |user: &str| {
        let mut c = Client::raw(&server);
        c.send(&hello(MECHANISM));
        let s = ClientSession::new(user, "whatever!", &nonce(1)).unwrap();
        match c.call(&auth(s.first())).1 {
            Response::AuthReply { data } => data,
            r => panic!("{r:?}"),
        }
    };
    let field = |m: &str, k: &str| {
        m.split(',')
            .find_map(|p| p.strip_prefix(k).map(str::to_string))
            .unwrap()
    };
    let (real, fake) = (first("alice"), first("mallory"));
    assert_eq!(field(&real, "i="), field(&fake, "i="));
    assert_eq!(field(&real, "s=").len(), field(&fake, "s=").len());
    // the same unknown name gets the same salt every time
    assert_eq!(field(&first("mallory"), "s="), field(&fake, "s="));
}

#[test]
fn a_replayed_client_final_fails() {
    let (_d, server) = start(|_| {});
    // a successful login, recorded
    let mut c = Client::raw(&server);
    c.send(&hello(MECHANISM));
    let mut s = ClientSession::new("alice", PASSWORD, &nonce(7)).unwrap();
    let first = s.first();
    let Response::AuthReply { data } = c.call(&auth(first.clone())).1 else {
        panic!()
    };
    let recorded = s.respond(&data).unwrap();
    assert!(matches!(
        c.call(&auth(recorded.clone())).1,
        Response::AuthReply { .. }
    ));
    drop(c);
    // played back on a new connection: the server's nonce half differs
    let mut c = Client::raw(&server);
    c.send(&hello(MECHANISM));
    assert!(matches!(c.call(&auth(first)).1, Response::AuthReply { .. }));
    assert_eq!(c.call(&auth(recorded)).1, auth_failed());
    assert!(c.closed());
}

#[test]
fn none_is_refused_once_there_are_users() {
    let (_d, server) = start(|_| {});
    let mut c = Client::raw(&server);
    let (_, r) = c.call(&hello("NONE"));
    assert!(
        matches!(&r, Response::Error { code: ErrorCode::AUTH_FAILED, message } if message.contains(MECHANISM)),
        "{r:?}"
    );
    assert!(c.closed());
    // and SCRAM is refused without users
    let (_d, server) = start(|cfg| cfg.users = None);
    let mut c = Client::raw(&server);
    let (_, r) = c.call(&hello(MECHANISM));
    assert!(
        matches!(
            r,
            Response::Error {
                code: ErrorCode::AUTH_FAILED,
                ..
            }
        ),
        "{r:?}"
    );
}

#[test]
fn requests_before_the_login_finishes_are_refused() {
    let (_d, server) = start(|_| {});
    // straight after Hello
    let mut c = Client::raw(&server);
    c.send(&hello(MECHANISM));
    let (_, r) = c.call(&Request::Get { key: "k".into() });
    assert!(
        matches!(
            r,
            Response::Error {
                code: ErrorCode::HANDSHAKE_REQUIRED,
                ..
            }
        ),
        "{r:?}"
    );
    assert!(c.closed());
    // between server-first and client-final
    let mut c = Client::raw(&server);
    c.send(&hello(MECHANISM));
    let s = ClientSession::new("alice", PASSWORD, &nonce(9)).unwrap();
    c.call(&auth(s.first()));
    let (_, r) = c.call(&Request::Ping);
    assert!(
        matches!(
            r,
            Response::Error {
                code: ErrorCode::HANDSHAKE_REQUIRED,
                ..
            }
        ),
        "{r:?}"
    );
    // a malformed client-first is the usual failure
    let mut c = Client::raw(&server);
    c.send(&hello(MECHANISM));
    assert_eq!(
        c.call(&auth("y,,n=alice,r=abcdefghijklmnopqrs".into())).1,
        auth_failed()
    );
}

#[test]
fn the_handshake_deadline_covers_the_whole_login() {
    let (_d, server) = start(|cfg| cfg.handshake_timeout = Duration::from_millis(600));
    let mut c = Client::raw(&server);
    c.send(&hello(MECHANISM));
    let mut s = ClientSession::new("alice", PASSWORD, &nonce(11)).unwrap();
    let Response::AuthReply { data } = c.call(&auth(s.first())).1 else {
        panic!()
    };
    let fin = s.respond(&data).unwrap();
    std::thread::sleep(Duration::from_millis(900));
    // the server has given up: the write may land, but no answer comes
    let _ = c.stream.write_all(&auth(fin).encode(99));
    assert!(c.closed());
}

#[test]
fn logins_in_progress_are_capped_in_all_and_per_address() {
    let (_d, server) = start(|cfg| {
        cfg.max_unauthenticated = 4;
        cfg.max_unauthenticated_per_ip = 2;
    });
    let a = Client::raw(&server);
    let b = Client::raw(&server);
    wait_for(|| server.unauthenticated() == 2);
    let mut third = Client::raw(&server);
    let (_, r) = third.recv().unwrap();
    assert!(
        matches!(&r, Response::Error { code: ErrorCode::BUSY, message } if message.contains("backoff")),
        "{r:?}"
    );
    drop((a, b));
    wait_for(|| server.unauthenticated() == 0);
    login(&server, "alice", PASSWORD).unwrap();
}

fn wait_for(cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !cond() {
        assert!(Instant::now() < deadline, "condition never held");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// slots come back however a login ends: hang-ups, timeouts, failures
#[test]
fn every_failed_login_gives_its_slot_back() {
    let (_d, server) = start(|cfg| {
        // long enough that a slow runner's pause doesn't end a login early
        cfg.handshake_timeout = Duration::from_secs(2);
        cfg.max_unauthenticated = 64;
        cfg.max_unauthenticated_per_ip = 64;
    });
    let server = Arc::new(server);
    let mut threads = Vec::new();
    for i in 0..60u64 {
        let server = server.clone();
        threads.push(std::thread::spawn(move || match i % 4 {
            // hang up at once
            0 => drop(Client::raw(&server)),
            // say nothing until the deadline
            1 => {
                let mut c = Client::raw(&server);
                assert!(c.closed());
            }
            // hang up mid-login
            2 => {
                let mut c = Client::raw(&server);
                c.send(&hello(MECHANISM));
                let s = ClientSession::new("alice", PASSWORD, &nonce(i)).unwrap();
                c.send(&auth(s.first()));
                let _ = c.recv();
            }
            // garbage instead of a client-first
            _ => {
                let mut c = Client::raw(&server);
                c.send(&hello(MECHANISM));
                c.send(&auth("garbage".into()));
                assert!(c.closed());
            }
        }));
    }
    for t in threads {
        t.join().unwrap();
    }
    wait_for(|| server.unauthenticated() == 0);
    login(&server, "alice", PASSWORD).unwrap();
}

// ---- the binary ----

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
}

fn add_user(file: &str, name: &str, password: &str, extra: &[&str]) -> std::process::Output {
    let mut child = bin()
        .args(["--users-file", file, "--add-user", name])
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // a refused command may exit before reading stdin: a broken pipe is fine
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{password}\n").as_bytes());
    child.wait_with_output().unwrap()
}

#[test]
fn add_and_remove_users_from_the_command_line() {
    let d = TestDir::new();
    let file = d.0.join("users");
    let f = file.to_str().unwrap();
    let out = add_user(f, "alice", PASSWORD, &["--iterations", "4096"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("added user alice"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");
    }
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        !text.contains(PASSWORD),
        "the password itself is never stored"
    );
    assert!(text.contains("#! iterations=4096"));

    assert!(add_user(f, "bob", "battery staple", &[]).status.success());
    let out = add_user(f, "alice", "a new password", &[]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("updated user alice"));
    // a file's count is fixed
    let out = add_user(f, "carol", "carol's password", &["--iterations", "5000"]);
    assert_eq!(out.status.code(), Some(2));
    // bad input
    for (name, pw, want) in [
        ("a b", PASSWORD, "user names"),
        ("dave", "short", "8 to 1024"),
        ("dave", "", "was empty"),
    ] {
        let out = add_user(f, name, pw, &[]);
        assert_eq!(out.status.code(), Some(2), "{name} {pw}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(want),
            "{name} {pw}"
        );
    }
    let out = bin()
        .args(["--users-file", f, "--remove-user", "bob"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = bin()
        .args(["--users-file", f, "--remove-user", "bob"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    let u = UsersFile::load(&env(), &file).unwrap();
    assert_eq!(u.len(), 1);
    assert!(u.contains("alice") && !u.contains("bob"));
    // no temp files left beside it: just the file and its edit lock
    let mut names: Vec<String> = std::fs::read_dir(&d.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["users", "users.lock"]);
}

#[cfg(unix)]
#[test]
fn a_users_file_others_can_read_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let d = TestDir::new();
    let file = d.0.join("users");
    let f = file.to_str().unwrap();
    assert!(add_user(f, "alice", PASSWORD, &["--iterations", "4096"])
        .status
        .success());
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    let data = d.0.join("data");
    let out = bin()
        .args([
            "--users-file",
            f,
            "--dir",
            data.to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("chmod 600"));
    assert!(!data.exists(), "refused before opening the data dir");
}

#[test]
fn print_config_shows_the_path_never_the_contents() {
    let d = TestDir::new();
    let file = d.0.join("users");
    let f = file.to_str().unwrap();
    assert!(add_user(f, "alice", PASSWORD, &["--iterations", "4096"])
        .status
        .success());
    let out = bin()
        .args(["--print-config", "--users-file", f])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(&format!("users_file = \"{}\"", f.replace('\\', "\\\\"))));
    assert!(!text.contains("secret") && !text.contains("alice"));
}
