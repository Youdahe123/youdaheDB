//! Attacks on youdahedb-cli (#21): hostile servers, hostile stored data,
//! password handling and the interactive line parser. Every child process
//! runs under a deadline and is killed and reaped if it overruns.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use youdaheDB::env::std_env;
use youdaheDB::scram::MIN_ITERATIONS;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::{self, ErrorCode, Request, Response, MAX_FRAME};
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> TestDir {
        let p = std::env::temp_dir().join(format!(
            "ydb-sec-cli-{}-{}",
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

const PASSWORD: &str = "s3cret-Pa55-xyzzy";

struct Running {
    server: Server,
    _dir: TestDir,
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
        let mut u = UsersFile::new(&std_env(), MIN_ITERATIONS).unwrap();
        u.set_password(&std_env(), "alice", PASSWORD).unwrap();
        Arc::new(u)
    });
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        users,
        ..ServerConfig::default()
    };
    Running {
        server: Server::start(engine, &std_env(), cfg).unwrap(),
        _dir: dir,
    }
}

struct Out {
    /// None: killed at the deadline (or by a signal).
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
}

impl Out {
    fn out(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// Runs the cli with `stdin`, killed after `limit`.
fn cli(args: &[&str], stdin: Vec<u8>, env: &[(&str, &str)], limit: Duration) -> Out {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_youdahedb-cli"));
    cmd.args(args)
        .env_remove("YOUDAHEDB_ADDR")
        .env_remove("YOUDAHEDB_PASSWORD")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let w = std::thread::spawn(move || {
        let _ = input.write_all(&stdin);
    });
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let ro = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        b
    });
    let re = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = w.join();
    Out {
        code: status.and_then(|s| s.code()),
        stdout: ro.join().unwrap(),
        stderr: String::from_utf8_lossy(&re.join().unwrap()).into_owned(),
    }
}

const LIMIT: Duration = Duration::from_secs(8);

fn fake(handler: impl Fn(TcpStream) + Send + Sync + 'static) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let h = Arc::new(handler);
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let h = h.clone();
            std::thread::spawn(move || h(s));
        }
    });
    addr
}

/// Answers HELLO with WELCOME, then every request with `answer`.
fn serve(mut s: TcpStream, answer: impl Fn(u32, &Request) -> Vec<u8>) {
    let Ok(f) = wire::read_frame(&mut s, MAX_FRAME) else {
        return;
    };
    let _ = s.write_all(
        &Response::Welcome {
            version: 1,
            capabilities: 0,
        }
        .encode(f.id),
    );
    while let Ok(f) = wire::read_frame(&mut s, MAX_FRAME) {
        let Ok(req) = Request::decode(f.kind, &f.body) else {
            return;
        };
        if s.write_all(&answer(f.id, &req)).is_err() {
            return;
        }
    }
}

fn not_a_crash(o: &Out, what: &str) {
    assert!(o.code.is_some(), "{what}: hung or killed; {}", o.stderr);
    assert_ne!(o.code, Some(101), "{what}: panicked: {}", o.stderr);
    assert!(!o.stderr.contains("panicked"), "{what}: {}", o.stderr);
}

// ---- a tiny JSON validator (objects, strings, null, bools, numbers) ----

fn json_ok(s: &str) -> bool {
    fn ws(b: &[u8], i: &mut usize) {
        while *i < b.len() && b" \t\r\n".contains(&b[*i]) {
            *i += 1;
        }
    }
    fn val(b: &[u8], i: &mut usize) -> bool {
        ws(b, i);
        match b.get(*i) {
            Some(b'"') => string(b, i),
            Some(b'{') => {
                *i += 1;
                ws(b, i);
                if b.get(*i) == Some(&b'}') {
                    *i += 1;
                    return true;
                }
                loop {
                    ws(b, i);
                    if !string(b, i) {
                        return false;
                    }
                    ws(b, i);
                    if b.get(*i) != Some(&b':') {
                        return false;
                    }
                    *i += 1;
                    if !val(b, i) {
                        return false;
                    }
                    ws(b, i);
                    match b.get(*i) {
                        Some(b',') => *i += 1,
                        Some(b'}') => {
                            *i += 1;
                            return true;
                        }
                        _ => return false,
                    }
                }
            }
            Some(b'-' | b'0'..=b'9') => {
                *i += 1;
                while *i < b.len() && b[*i].is_ascii_digit() {
                    *i += 1;
                }
                true
            }
            _ => {
                for lit in [&b"null"[..], b"true", b"false"] {
                    if b[*i..].starts_with(lit) {
                        *i += lit.len();
                        return true;
                    }
                }
                false
            }
        }
    }
    fn string(b: &[u8], i: &mut usize) -> bool {
        if b.get(*i) != Some(&b'"') {
            return false;
        }
        *i += 1;
        while let Some(&c) = b.get(*i) {
            *i += 1;
            match c {
                b'"' => return true,
                0..=0x1f => return false,
                b'\\' => match b.get(*i) {
                    Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => *i += 1,
                    Some(b'u') => {
                        let h = b.get(*i + 1..*i + 5);
                        if !h.is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) {
                            return false;
                        }
                        *i += 5;
                    }
                    _ => return false,
                },
                _ => {}
            }
        }
        false
    }
    let b = s.as_bytes();
    let mut i = 0;
    val(b, &mut i) && {
        ws(b, &mut i);
        i == b.len()
    }
}

#[test]
fn json_validator_self_check() {
    assert!(json_ok(r#"{"a":"\u001b","b":null,"c":{"d":5}}"#));
    assert!(!json_ok("{\"a\":\"\x1b\"}"));
    assert!(!json_ok("youdahedb-cli: a client"));
}

// ---- 1. hostile server / hostile data ----

/// Every character a terminal acts on or that hides or reorders text.
const NASTY: &str = "a\x1b]0;pwned\x07\x1b[2J\x1b[31mRED\u{9b}31m\u{85}\r\nFORGED\tROW\0\
                     \u{202e}evil\u{2066}x\u{2069}\u{7f}\\";
/// Invisible or bidi characters that aren't `char::is_control`.
const INVISIBLE: &[char] = &[
    '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{061c}', '\u{2028}', '\u{2029}',
    '\u{2060}', '\u{feff}',
];

fn bad_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        || INVISIBLE.contains(&c)
}

fn hostile_server(value: String) -> String {
    fake(move |s| {
        let value = value.clone();
        serve(s, move |id, req| match req {
            Request::Get { .. } => Response::Value(Some(value.clone())).encode(id),
            Request::Scan { .. } => Response::Rows {
                rows: vec![(value.clone(), value.clone())],
                next: None,
            }
            .encode(id),
            _ => Response::Error {
                code: ErrorCode::ENGINE,
                message: value.clone(),
            }
            .encode(id),
        })
    })
}

#[test]
fn control_and_bidi_never_reach_the_terminal() {
    let addr = hostile_server(NASTY.to_string());
    for args in [
        vec!["get", "k"],
        vec!["scan"],
        vec!["delete", "k"], // the error message is hostile too
    ] {
        let mut a = vec!["--addr", addr.as_str(), "--no-retry"];
        a.extend(args.iter());
        let o = cli(&a, vec![], &[], LIMIT);
        not_a_crash(&o, &format!("{args:?}"));
        let text = o.out() + &o.stderr;
        // exactly one line of output per row or error
        assert_eq!(text.matches('\n').count(), 1, "{args:?}: {text:?}");
        let raw: Vec<char> = text
            .trim_end_matches('\n')
            .chars()
            .filter(|&c| {
                c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
            .filter(|&c| c != '\t')
            .collect();
        assert!(raw.is_empty(), "{args:?}: raw {raw:?} in {text:?}");
    }
}

/// U+200B..U+200F, U+061C, U+2028/9, U+2060 and U+FEFF are printed raw: a
/// key `admin\u{200b}` looks exactly like `admin`, an RLM/ALM reorders
/// neutral text, and U+2028 is a line break to some terminals and viewers.
#[test]
fn invisible_and_bidi_marks_are_escaped_in_human_output() {
    let v: String = INVISIBLE.iter().map(|c| format!("x{c}")).collect();
    let addr = hostile_server(v);
    let o = cli(
        &["--addr", &addr, "--no-retry", "get", "k"],
        vec![],
        &[],
        LIMIT,
    );
    not_a_crash(&o, "get");
    let leaked: Vec<char> = o
        .out()
        .chars()
        .filter(|&c| bad_char(c) && c != '\n')
        .collect();
    assert!(leaked.is_empty(), "printed raw: {leaked:?}");
}

#[test]
fn json_output_stays_valid_for_hostile_data() {
    let mut v = NASTY.to_string();
    v.extend(INVISIBLE);
    v.push_str("\"}{\"forged\":1");
    let addr = hostile_server(v.clone());
    for cmd in [vec!["get", "k"], vec!["scan"], vec!["delete", "k"]] {
        let mut a = vec!["--addr", addr.as_str(), "--no-retry", "--json"];
        a.extend(cmd.iter());
        let o = cli(&a, vec![], &[], LIMIT);
        not_a_crash(&o, "json");
        for line in o.out().lines().chain(o.stderr.lines()) {
            assert!(json_ok(line), "{cmd:?}: not JSON: {line:?}");
        }
        assert_eq!(o.out().lines().count() + o.stderr.lines().count(), 1);
    }
}

/// Interactive `help` in --json mode writes the plain help text to stdout,
/// so a script reading NDJSON from stdout gets ~50 non-JSON lines.
#[test]
fn interactive_json_stdout_is_only_json() {
    let srv = start(false);
    let addr = srv.server.local_addr().to_string();
    let o = cli(
        &["--addr", &addr, "--no-retry", "--json"],
        b"put a 1\nhelp\nget a\n".to_vec(),
        &[],
        LIMIT,
    );
    not_a_crash(&o, "interactive json");
    let bad: Vec<String> = o
        .out()
        .lines()
        .filter(|l| !json_ok(l))
        .map(String::from)
        .collect();
    assert!(
        bad.is_empty(),
        "{} non-JSON lines, first {:?}",
        bad.len(),
        bad.first()
    );
}

/// A server answering `scan a b` with a row outside [a, b) is believed.
#[test]
fn scan_rows_outside_the_requested_range_are_refused() {
    let addr = fake(|s| {
        serve(s, |id, _| {
            Response::Rows {
                rows: vec![("zzz-not-in-range".into(), "v".into())],
                next: None,
            }
            .encode(id)
        })
    });
    let o = cli(
        &["--addr", &addr, "--no-retry", "scan", "a", "b"],
        vec![],
        &[],
        LIMIT,
    );
    not_a_crash(&o, "scan");
    assert!(!o.out().contains("zzz"), "printed {:?}", o.out());
}

#[test]
fn malformed_frames_exit_6_quickly_without_huge_allocations() {
    let cases: Vec<Vec<u8>> = vec![
        u32::MAX.to_le_bytes().to_vec(),     // a 4 GiB frame
        5u32.to_le_bytes().to_vec(),         // shorter than its header
        b"HTTP/1.1 200 OK\r\n\r\n".to_vec(), // not the protocol
        {
            // ROWS claiming 4 billion rows in a tiny body
            let mut f = Response::Rows {
                rows: vec![],
                next: None,
            }
            .encode(2);
            f[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
            f
        },
        {
            // a key length past the body
            let mut f = Response::Value(Some("x".into())).encode(2);
            f[11..15].copy_from_slice(&u32::MAX.to_le_bytes());
            f
        },
    ];
    for (n, bytes) in cases.into_iter().enumerate() {
        let addr = fake(move |s| {
            let b = bytes.clone();
            serve(s, move |_, _| b.clone())
        });
        let t = Instant::now();
        let o = cli(
            &["--addr", &addr, "--no-retry", "--timeout", "2s", "get", "k"],
            vec![],
            &[],
            LIMIT,
        );
        not_a_crash(&o, &format!("case {n}"));
        assert!(
            matches!(o.code, Some(3 | 6)),
            "case {n}: {:?} {}",
            o.code,
            o.stderr
        );
        assert!(t.elapsed() < Duration::from_secs(4), "case {n}: slow");
    }
}

#[test]
fn a_server_that_drips_bytes_is_cut_off_at_the_timeout() {
    let addr = fake(|mut s| {
        let _ = wire::read_frame(&mut s, MAX_FRAME);
        let w = Response::Welcome {
            version: 1,
            capabilities: 0,
        }
        .encode(1);
        for b in w.iter().cycle().take(200) {
            if s.write_all(&[*b]).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let t = Instant::now();
    let o = cli(
        &["--addr", &addr, "--no-retry", "--timeout", "300ms", "ping"],
        vec![],
        &[],
        LIMIT,
    );
    not_a_crash(&o, "drip");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
}

#[test]
fn welcome_without_auth_is_refused_and_password_stays_secret() {
    let addr = fake(|s| serve(s, |id, _| Response::Ok.encode(id)));
    let o = cli(
        &["--addr", &addr, "--no-retry", "--user", "alice", "ping"],
        vec![],
        &[("YOUDAHEDB_PASSWORD", PASSWORD)],
        LIMIT,
    );
    not_a_crash(&o, "no auth");
    assert_eq!(o.code, Some(6), "{}", o.stderr);
    assert!(!o.stderr.contains(PASSWORD) && !o.out().contains(PASSWORD));
}

/// `--timeout 18446744073709551615s` parses, then `now() + io_timeout`
/// overflows in Client::call_once once the process is over a second old.
#[test]
fn a_huge_timeout_does_not_panic() {
    let addr = fake(|mut s| {
        let Ok(f) = wire::read_frame(&mut s, MAX_FRAME) else {
            return;
        };
        // a slow but legal handshake: the client's clock passes 1 s
        std::thread::sleep(Duration::from_millis(1200));
        let _ = s.write_all(
            &Response::Welcome {
                version: 1,
                capabilities: 0,
            }
            .encode(f.id),
        );
        while let Ok(f) = wire::read_frame(&mut s, MAX_FRAME) {
            let _ = s.write_all(&Response::Pong.encode(f.id));
        }
    });
    let o = cli(
        &[
            "--addr",
            &addr,
            "--no-retry",
            "--timeout",
            "18446744073709551615s",
            "ping",
        ],
        vec![],
        &[],
        LIMIT,
    );
    not_a_crash(&o, "huge timeout");
}

// ---- 2. passwords ----

fn private_file(dir: &TestDir, name: &str, bytes: &[u8]) -> String {
    let p = dir.0.join(name);
    std::fs::write(&p, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    p.to_str().unwrap().to_string()
}

#[test]
fn the_password_never_appears_in_any_output() {
    let srv = start(true);
    let addr = srv.server.local_addr().to_string();
    let dir = TestDir::new();
    let wrong = "WRONG-pw-\x1b[31m-marker";
    let pf = private_file(&dir, "pw", format!("{wrong}\nsecond line\n").as_bytes());
    for json in [false, true] {
        let mut a = vec!["--addr", addr.as_str(), "--no-retry", "--user", "alice"];
        if json {
            a.push("--json");
        }
        let mut f = a.clone();
        f.extend(["--password-file", pf.as_str(), "ping"]);
        let o = cli(&f, vec![], &[], LIMIT);
        assert_eq!(o.code, Some(4), "{}", o.stderr);
        assert!(!(o.out() + &o.stderr).contains("WRONG-pw"), "{}", o.stderr);
        a.push("ping");
        let o = cli(&a, vec![], &[("YOUDAHEDB_PASSWORD", wrong)], LIMIT);
        assert_eq!(o.code, Some(4), "{}", o.stderr);
        assert!(!(o.out() + &o.stderr).contains("WRONG-pw"), "{}", o.stderr);
    }
}

#[cfg(unix)] // file modes and symlinks
#[test]
fn odd_password_files_are_refused_cleanly() {
    use std::os::unix::fs::PermissionsExt;
    let srv = start(true);
    let addr = srv.server.local_addr().to_string();
    let dir = TestDir::new();
    let sub = dir.0.join("adir");
    std::fs::create_dir(&sub).unwrap();
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
    let open = dir.0.join("open");
    std::fs::write(&open, PASSWORD).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).unwrap();
    let link = dir.0.join("link");
    std::os::unix::fs::symlink(&open, &link).unwrap();
    let huge = private_file(&dir, "huge", &vec![b'a'; 8 << 20]);
    let binary = private_file(&dir, "bin", b"\xff\xfe\n");
    for p in [
        sub.to_str().unwrap(),
        open.to_str().unwrap(),
        link.to_str().unwrap(),
        huge.as_str(),
        binary.as_str(),
        "/nonexistent/x",
    ] {
        let o = cli(
            &[
                "--addr",
                &addr,
                "--no-retry",
                "--user",
                "alice",
                "--password-file",
                p,
                "ping",
            ],
            vec![],
            &[],
            LIMIT,
        );
        not_a_crash(&o, p);
        assert!(
            matches!(o.code, Some(2 | 4)),
            "{p}: {:?} {}",
            o.code,
            o.stderr
        );
    }
}

/// A FIFO (or any device that blocks on open) as --password-file hangs the
/// cli forever in File::open, before the privacy check and outside every
/// --timeout.
#[cfg(unix)] // mkfifo
#[test]
fn a_fifo_password_file_does_not_hang() {
    let dir = TestDir::new();
    let fifo = dir.0.join("fifo");
    let st = Command::new("mkfifo")
        .arg("-m")
        .arg("600")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(st.success());
    let o = cli(
        &[
            "--addr",
            "127.0.0.1:1",
            "--no-retry",
            "--timeout",
            "200ms",
            "--user",
            "alice",
            "--password-file",
            fifo.to_str().unwrap(),
            "ping",
        ],
        vec![],
        &[],
        Duration::from_secs(3),
    );
    assert!(
        o.code.is_some(),
        "still blocked in open() after 3 s; killed"
    );
}

/// The first line is the password, but the whole file (up to 64 KiB) must
/// be UTF-8: a multibyte char cut by the 64 KiB read limit, or any binary
/// later in the file, refuses a valid password.
#[test]
fn bytes_after_the_first_line_dont_matter() {
    let srv = start(true);
    let addr = srv.server.local_addr().to_string();
    let dir = TestDir::new();
    let mut body = format!("{PASSWORD}\n").into_bytes();
    body.resize(64 * 1024 - 1, b'#');
    body.extend("\u{e9}".as_bytes()); // straddles the 64 KiB cut
    let pf = private_file(&dir, "pw", &body);
    let o = cli(
        &[
            "--addr",
            &addr,
            "--no-retry",
            "--user",
            "alice",
            "--password-file",
            &pf,
            "ping",
        ],
        vec![],
        &[],
        LIMIT,
    );
    assert_eq!(o.code, Some(0), "{}", o.stderr);
}

// ---- 3. the interactive line parser ----

#[test]
fn odd_lines_never_panic() {
    let srv = start(false);
    let addr = srv.server.local_addr().to_string();
    let long = format!("get \"{}\"", "\\u{1F600}".repeat(200_000));
    let lines: Vec<String> = [
        "get \"\\",
        "get \"\\u",
        "get \"\\u{",
        "get \"\\u{}\"",
        "get \"\\u{110000}\"",
        "get \"\\u{D800}\"",
        "get \"\\u{0000041}\"",
        "get \"\\u{FFFFFFFFFFFFFFFFFFFF}\"",
        "get \"\\u{\u{e9}}\"",
        "get \"\\x\"",
        "get \"\\x7\"",
        "get \"\\x\u{e9}1\"",
        "get \"\\x1\u{1F600}\"",
        "get \"\\xFF\"",
        "get \"\\\u{1F600}\"",
        "get '",
        "get \"",
        "get \"\" ''",
        "\\",
        "\u{1F600} \u{a0}\u{3000}",
        "\0\0\0",
        "scan --limit 18446744073709551615",
        "scan --limit -1",
        "scan --limit",
        "get --raw",
        "put k",
        "put k -",
        "put -- -",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([long, format!("get {}", "k".repeat(3 << 20))])
    .collect();
    for line in lines {
        let mut input = line.clone().into_bytes();
        input.push(b'\n');
        let o = cli(&["--addr", &addr, "--no-retry"], input, &[], LIMIT);
        let shown: String = line.chars().take(40).collect();
        not_a_crash(&o, &shown);
    }
    // a final line with no newline, and invalid UTF-8
    for input in [b"ping".to_vec(), b"get \xff\xfe\n".to_vec()] {
        let o = cli(&["--addr", &addr, "--no-retry"], input, &[], LIMIT);
        not_a_crash(&o, "raw");
    }
}

/// `\xHH` is documented as two hex digits, but u8::from_str_radix accepts a
/// sign, so `"\x+7"` is BEL: an escape that should be an error.
#[test]
fn x_escape_takes_only_hex_digits() {
    let srv = start(false);
    let addr = srv.server.local_addr().to_string();
    let o = cli(
        &["--addr", &addr, "--no-retry"],
        b"put k \"\\x+7\"\nget k\n".to_vec(),
        &[],
        LIMIT,
    );
    not_a_crash(&o, "x+");
    assert_eq!(o.code, Some(2), "accepted; stdout {:?}", o.out());
}
