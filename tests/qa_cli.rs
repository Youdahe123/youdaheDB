//! QA for youdahedb-cli (#21): exit codes, strict JSON, grammar, scripts.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use youdaheDB::env::std_env;
use youdaheDB::scram::MIN_ITERATIONS;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::{self, ErrorCode, Request, Response, MAX_FRAME, MAX_KEY_LEN};
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> TestDir {
        let p = std::env::temp_dir().join(format!(
            "ydb-qa-cli-{}-{}",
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

const PASSWORD: &str = "correct horse";

struct Running {
    server: Server,
    _dir: TestDir,
}

impl Running {
    fn addr(&self) -> String {
        self.server.local_addr().to_string()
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

#[derive(Debug)]
struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn cli_bytes(args: &[&str], stdin: &[u8], env: &[(&str, &str)]) -> Out {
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
    let data = stdin.to_vec();
    // a writer thread: a big stdin can't deadlock against a full stdout
    let w = std::thread::spawn(move || {
        let _ = input.write_all(&data);
    });
    let o = child.wait_with_output().unwrap();
    w.join().unwrap();
    Out {
        code: o.status.code().expect("exited, not killed by a signal"),
        stdout: String::from_utf8(o.stdout).unwrap(),
        stderr: String::from_utf8(o.stderr).unwrap(),
    }
}

fn cli(args: &[&str], stdin: &str) -> Out {
    cli_bytes(args, stdin.as_bytes(), &[])
}

/// The cli against `srv`, no retries, with `stdin`.
fn run_in(srv: &Running, args: &[&str], stdin: &[u8]) -> Out {
    let addr = srv.addr();
    let mut a = vec!["--addr", addr.as_str(), "--no-retry"];
    a.extend_from_slice(args);
    cli_bytes(&a, stdin, &[])
}

fn run(srv: &Running, args: &[&str]) -> Out {
    run_in(srv, args, b"")
}

#[track_caller]
fn ok(o: &Out) -> &str {
    assert_eq!(o.code, 0, "stderr: {}", o.stderr);
    &o.stdout
}

fn dead_addr() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

/// A server for exactly one connection; join it after the cli exits.
fn fake_once(handler: impl FnOnce(TcpStream) + Send + 'static) -> (String, JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let h = std::thread::spawn(move || {
        if let Ok((s, _)) = l.accept() {
            handler(s);
        }
    });
    (addr, h)
}

/// Reads the Hello, answers with `hello`, then answers one request.
fn script_server(
    mut s: TcpStream,
    hello: impl Fn(u32) -> Vec<u8>,
    answer: impl Fn(u32) -> Vec<u8>,
) {
    let f = wire::read_frame(&mut s, MAX_FRAME).unwrap();
    assert!(matches!(
        Request::decode(f.kind, &f.body),
        Ok(Request::Hello { .. })
    ));
    let _ = s.write_all(&hello(f.id));
    if let Ok(f) = wire::read_frame(&mut s, MAX_FRAME) {
        let _ = s.write_all(&answer(f.id));
    }
    // until the client hangs up
    let _ = s.read(&mut [0u8; 64]);
}

fn welcome(id: u32) -> Vec<u8> {
    Response::Welcome {
        version: 1,
        capabilities: 0,
    }
    .encode(id)
}

fn server_error(code: ErrorCode, message: &'static str) -> impl Fn(u32) -> Vec<u8> {
    move |id| {
        Response::Error {
            code,
            message: message.into(),
        }
        .encode(id)
    }
}

// ---- a strict JSON (RFC 8259) parser, test-only ----

#[derive(Debug, PartialEq)]
enum J {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    #[track_caller]
    fn get(&self, k: &str) -> &J {
        match self {
            J::Obj(m) => {
                let hits: Vec<_> = m.iter().filter(|(n, _)| n == k).collect();
                assert_eq!(hits.len(), 1, "key {k:?} in {self:?}");
                &hits[0].1
            }
            _ => panic!("not an object: {self:?}"),
        }
    }
    #[track_caller]
    fn str(&self) -> &str {
        match self {
            J::Str(s) => s,
            _ => panic!("not a string: {self:?}"),
        }
    }
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

fn parse_json(text: &str) -> Result<J, String> {
    let mut p = P {
        s: text.as_bytes(),
        i: 0,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != p.s.len() {
        return Err(format!("trailing data at {}", p.i));
    }
    Ok(v)
}

#[track_caller]
fn json(text: &str) -> J {
    parse_json(text).unwrap_or_else(|e| panic!("invalid JSON ({e}): {text:?}"))
}

impl P<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }
    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }
    fn lit(&mut self, w: &str, v: J) -> Result<J, String> {
        if self.s[self.i..].starts_with(w.as_bytes()) {
            self.i += w.len();
            Ok(v)
        } else {
            Err(format!("bad literal at {}", self.i))
        }
    }
    fn value(&mut self, depth: usize) -> Result<J, String> {
        if depth > 64 {
            return Err("too deep".into());
        }
        match self.peek().ok_or("eof")? {
            b'n' => self.lit("null", J::Null),
            b't' => self.lit("true", J::Bool(true)),
            b'f' => self.lit("false", J::Bool(false)),
            b'"' => self.string().map(J::Str),
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                self.ws();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    return Ok(J::Arr(v));
                }
                loop {
                    self.ws();
                    v.push(self.value(depth + 1)?);
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(J::Arr(v));
                        }
                        _ => return Err(format!("bad array at {}", self.i)),
                    }
                }
            }
            b'{' => {
                self.i += 1;
                let mut m = Vec::new();
                self.ws();
                if self.peek() == Some(b'}') {
                    self.i += 1;
                    return Ok(J::Obj(m));
                }
                loop {
                    self.ws();
                    if self.peek() != Some(b'"') {
                        return Err(format!("object key at {}", self.i));
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.peek() != Some(b':') {
                        return Err(format!("missing : at {}", self.i));
                    }
                    self.i += 1;
                    self.ws();
                    m.push((k, self.value(depth + 1)?));
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(J::Obj(m));
                        }
                        _ => return Err(format!("bad object at {}", self.i)),
                    }
                }
            }
            b'-' | b'0'..=b'9' => self.number(),
            c => Err(format!("unexpected {c:#x} at {}", self.i)),
        }
    }
    fn digits(&mut self) -> usize {
        let st = self.i;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        self.i - st
    }
    fn number(&mut self) -> Result<J, String> {
        let st = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return Err(format!("bad number at {st}")),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if self.digits() == 0 {
                return Err(format!("bad fraction at {st}"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if self.digits() == 0 {
                return Err(format!("bad exponent at {st}"));
            }
        }
        Ok(J::Num(
            String::from_utf8(self.s[st..self.i].to_vec()).unwrap(),
        ))
    }
    fn hex4(&mut self) -> Result<u32, String> {
        let h = self.s.get(self.i..self.i + 4).ok_or("short \\u")?;
        let h = std::str::from_utf8(h).map_err(|_| "bad \\u")?;
        if !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("bad \\u{h}"));
        }
        self.i += 4;
        Ok(u32::from_str_radix(h, 16).unwrap())
    }
    fn string(&mut self) -> Result<String, String> {
        self.i += 1; // the opening quote
        let mut out = Vec::new();
        loop {
            let c = self.peek().ok_or("unterminated string")?;
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).map_err(|_| "not UTF-8".into()),
                b'\\' => {
                    let e = self.peek().ok_or("eof in escape")?;
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let u = self.hex4()?;
                            let cp = if (0xD800..0xDC00).contains(&u) {
                                if self.s.get(self.i..self.i + 2) != Some(b"\\u") {
                                    return Err("lone high surrogate".into());
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err("bad low surrogate".into());
                                }
                                0x10000 + ((u - 0xD800) << 10) + (lo - 0xDC00)
                            } else if (0xDC00..0xE000).contains(&u) {
                                return Err("lone low surrogate".into());
                            } else {
                                u
                            };
                            char::from_u32(cp).ok_or("bad code point")?
                        }
                        _ => return Err(format!("bad escape \\{}", e as char)),
                    };
                    let mut b = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                }
                c if c < 0x20 => return Err(format!("raw control {c:#x} in string")),
                c => out.push(c),
            }
        }
    }
}

#[test]
fn the_validator_itself_is_strict() {
    for bad in [
        "",
        "{",
        "{\"a\":1,}",
        "[1,]",
        "\"\u{1}\"",
        "\"\\x41\"",
        "\"\\ud800\"",
        "\"\\udc00\"",
        "01",
        "1.",
        "{\"a\" 1}",
        "{} {}",
        "nul",
        "'a'",
    ] {
        assert!(parse_json(bad).is_err(), "accepted {bad:?}");
    }
    assert_eq!(
        json("{\"k\":\"a\\u00e9\\ud83d\\ude00\\n\",\"n\":-1.5e3,\"x\":[null,true]}")
            .get("k")
            .str(),
        "a\u{e9}\u{1F600}\n"
    );
}

/// Every line of `s` is one JSON object.
#[track_caller]
fn ndjson(s: &str) -> Vec<J> {
    assert!(s.is_empty() || s.ends_with('\n'), "unterminated: {s:?}");
    s.lines()
        .map(|l| {
            let v = json(l);
            assert!(matches!(v, J::Obj(_)), "not an object: {l:?}");
            v
        })
        .collect()
}

#[track_caller]
fn json_error(o: &Out, kind: &str) {
    let e = ndjson(&o.stderr);
    assert_eq!(e.len(), 1, "{:?}", o.stderr);
    let e = e[0].get("error");
    assert_eq!(e.get("kind").str(), kind, "{:?}", o.stderr);
    assert_eq!(e.get("exit"), &J::Num(o.code.to_string()));
    e.get("message").str();
    assert!(matches!(e.get("server_code"), J::Null | J::Num(_)));
}

// ---- every exit code ----

#[test]
fn every_exit_code_in_the_help_table_human_and_json() {
    let srv = start(false);
    let users = start(true);
    let pw = TestDir::new();
    let pw_path = {
        let p = pw.0.join("pw");
        std::fs::write(&p, "wrong\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        p.to_str().unwrap().to_string()
    };

    // 0
    for json_flag in [false, true] {
        let mut a = vec![];
        if json_flag {
            a.push("--json");
        }
        a.push("ping");
        let o = run(&srv, &a);
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(o.stderr.is_empty());
    }

    // 1: human prints nothing, JSON prints null, both exit 1; --raw too
    let o = run(&srv, &["get", "missing"]);
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (1, "", ""));
    let o = run(&srv, &["get", "--raw", "missing"]);
    assert_eq!((o.code, o.stdout.as_str()), (1, ""));
    let o = run(&srv, &["--json", "get", "missing"]);
    assert_eq!(o.code, 1);
    let v = ndjson(&o.stdout);
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].get("key").str(), "missing");
    assert_eq!(v[0].get("value"), &J::Null);
    assert!(o.stderr.is_empty());

    // 2
    let o = run(&srv, &["--json", "get"]);
    assert_eq!(o.code, 2);
    json_error(&o, "usage");
    assert!(o.stdout.is_empty());

    // 3: nothing listening
    let dead = dead_addr();
    for j in [false, true] {
        let mut a = vec!["--addr", dead.as_str(), "--no-retry"];
        if j {
            a.push("--json");
        }
        a.push("ping");
        let o = cli(&a, "");
        assert_eq!(o.code, 3, "{}", o.stderr);
        if j {
            json_error(&o, "network");
        }
    }

    // 4: a wrong password, and no login against a server with users
    let o = run(
        &users,
        &[
            "--json",
            "--user",
            "alice",
            "--password-file",
            &pw_path,
            "ping",
        ],
    );
    assert_eq!(o.code, 4, "{}", o.stderr);
    json_error(&o, "auth");
    let o = run(&users, &["--json", "ping"]);
    assert_eq!(o.code, 4, "{}", o.stderr);
    json_error(&o, "auth");

    // 5: a server error, with its code in the JSON
    let (addr, h) =
        fake_once(|s| script_server(s, welcome, server_error(ErrorCode::ENGINE, "disk")));
    let o = cli(
        &["--addr", &addr, "--no-retry", "--json", "put", "k", "v"],
        "",
    );
    h.join().unwrap();
    assert_eq!(o.code, 5, "{}", o.stderr);
    json_error(&o, "server");
    assert_eq!(
        json(o.stderr.trim_end()).get("error").get("server_code"),
        &J::Num(ErrorCode::ENGINE.0.to_string())
    );

    // 6: UNSUPPORTED_VERSION at the handshake
    let (addr, h) = fake_once(|s| {
        script_server(
            s,
            server_error(ErrorCode::UNSUPPORTED_VERSION, "v9 only"),
            |_| vec![],
        )
    });
    let o = cli(&["--addr", &addr, "--no-retry", "--json", "ping"], "");
    h.join().unwrap();
    assert_eq!(o.code, 6, "{}", o.stderr);
    json_error(&o, "protocol");

    // 6: a reply with the wrong kind (a Pong to a Get)
    let (addr, h) = fake_once(|s| script_server(s, welcome, |id| Response::Pong.encode(id)));
    let o = cli(&["--addr", &addr, "--no-retry", "get", "k"], "");
    h.join().unwrap();
    assert_eq!(o.code, 6, "{}", o.stderr);
}

#[test]
fn a_huge_timeout_does_not_panic() {
    let srv = start(false);
    for t in [
        "18446744073709551615s",
        "307445734561825860m",
        "18446744073709551615ms",
    ] {
        // over the 1-day cap: refused as usage, never a panic (101)
        let o = run(&srv, &["--timeout", t, "ping"]);
        assert_eq!(o.code, 2, "--timeout {t}: {}", o.stderr);
    }
    ok(&run(&srv, &["--timeout", "1440m", "ping"]));
    // a minute count that overflows when multiplied by 60
    let o = run(&srv, &["--timeout", "307445734561825861m", "ping"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
}

#[test]
fn a_malformed_address_is_a_usage_error_not_retry_later() {
    // a typo can't be fixed by retrying: exit 3 tells a script to loop
    for addr in ["nonsense", "127.0.0.1", "127.0.0.1:99999"] {
        let o = cli(&["--addr", addr, "--no-retry", "ping"], "");
        assert_eq!(o.code, 2, "--addr {addr}: {}", o.stderr);
    }
}

// ---- JSON output ----

const TRICKY: &[&str] = &[
    "plain",
    "",
    "quote \" and backslash \\ and both \\\"",
    "slash / and \\/",
    "h\u{e9}llo w\u{f6}rld \u{65e5}\u{672c}\u{8a9e}",
    "astral \u{1F600}\u{1D11E}\u{10FFFF}",
    "\u{0}\u{1}\u{7}\u{8}\u{9}\u{a}\u{b}\u{c}\u{d}\u{1b}\u{1f}\u{7f}",
    "line sep \u{2028} para sep \u{2029}",
    "bidi \u{202E}evil\u{202C} \u{2066}x\u{2069}",
    "\u{feff}bom and \u{fffd} replacement",
    "{\"key\":\"fake\",\"value\":\"row\"}\n{\"injected\":true}",
    "trailing newline\n",
];

#[test]
fn json_output_is_strictly_valid_and_round_trips() {
    let srv = start(false);
    for (i, v) in TRICKY.iter().enumerate() {
        let key = format!("k{i:02}");
        // stdin: exact bytes, including NUL, which argv can't carry
        let o = run_in(&srv, &["put", &key, "-"], v.as_bytes());
        assert_eq!(ok(&o), "OK\n");
        let o = run(&srv, &["--json", "get", &key]);
        let rows = ndjson(ok(&o));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("key").str(), key);
        assert_eq!(rows[0].get("value").str(), *v, "value {i}");
        // --raw is exact
        assert_eq!(ok(&run(&srv, &["get", "--raw", &key])), *v);
        // human output: one line, no raw control or bidi characters
        let h = run(&srv, &["get", &key]);
        let line = ok(&h).strip_suffix('\n').unwrap();
        assert!(
            !line.chars().any(|c| c.is_control()
                || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')),
            "{line:?}"
        );
    }
    let o = run(&srv, &["--json", "scan"]);
    let rows = ndjson(ok(&o));
    assert_eq!(rows.len(), TRICKY.len());
    for (i, r) in rows.iter().enumerate() {
        assert_eq!(r.get("value").str(), TRICKY[i]);
    }
}

#[test]
fn tricky_keys_round_trip_in_json() {
    let srv = start(false);
    let keys = [
        "a\"b",
        "back\\slash",
        "tab\tkey",
        "nl\nkey",
        "\u{1F680}rocket",
        "\u{1b}[31mred",
        "-dash",
        "--ddash",
    ];
    for k in keys {
        ok(&run(&srv, &["put", "--", k, "v"]));
    }
    let rows = ndjson(ok(&run(&srv, &["--json", "scan"])));
    let mut got: Vec<&str> = rows.iter().map(|r| r.get("key").str()).collect();
    let mut want = keys.to_vec();
    want.sort();
    got.sort();
    assert_eq!(got, want);
    for k in keys {
        let r = ndjson(ok(&run(&srv, &["--json", "get", "--", k])));
        assert_eq!(r[0].get("key").str(), k);
        assert_eq!(r[0].get("value").str(), "v");
    }
}

#[test]
fn a_server_error_message_is_valid_json_and_escaped_for_humans() {
    let msg = "bad \"thing\"\\\n\u{1b}[2J\u{0}\u{202E}\u{1F600}";
    let (addr, h) =
        fake_once(move |s| script_server(s, welcome, server_error(ErrorCode::ENGINE, msg)));
    let o = cli(&["--addr", &addr, "--no-retry", "--json", "ping"], "");
    h.join().unwrap();
    assert_eq!(o.code, 5);
    json_error(&o, "server");
    assert_eq!(
        json(o.stderr.trim_end()).get("error").get("message").str(),
        msg
    );

    let (addr, h) =
        fake_once(move |s| script_server(s, welcome, server_error(ErrorCode::ENGINE, msg)));
    let o = cli(&["--addr", &addr, "--no-retry", "ping"], "");
    h.join().unwrap();
    assert_eq!(o.code, 5);
    let line = o.stderr.strip_suffix('\n').unwrap();
    assert!(!line.contains('\n') && !line.contains('\u{1b}') && !line.contains('\u{0}'));
    assert!(!line.contains('\u{202E}'), "{line:?}");
}

// ---- grammar ----

#[test]
fn json_flag_placement() {
    let srv = start(false);
    ok(&run(&srv, &["put", "k", "v"]));
    // global, anywhere before the command, repeated
    for a in [
        &["--json", "get", "k"][..],
        &["--json", "--json", "get", "k"],
        &["--timeout", "2s", "--json", "get", "k"],
        &["--json", "--", "get", "k"],
    ] {
        let rows = ndjson(ok(&run(&srv, a)));
        assert_eq!(rows[0].get("value").str(), "v", "{a:?}");
    }
    // after the command: a command option it doesn't have, or an argument
    for a in [
        &["get", "--json", "k"][..],
        &["get", "k", "--json"],
        &["ping", "--json"],
    ] {
        let o = run(&srv, a);
        assert_eq!(o.code, 2, "{a:?}: {}", o.stderr);
        assert!(o.stderr.starts_with("youdahedb-cli: "), "{a:?}");
        assert!(o.stdout.is_empty());
    }
    // after --, `--json` is the command
    let o = run(&srv, &["--", "--json", "ping"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
    // a JSON usage error, whatever comes before --json
    let o = run(&srv, &["--bogus", "--json", "ping"]);
    assert_eq!(o.code, 2);
    json_error(&o, "usage");
}

#[test]
fn double_dash_in_both_places_and_repeated_flags() {
    let srv = start(false);
    ok(&run(&srv, &["put", "--", "--weird", "1"]));
    ok(&run(&srv, &["--", "put", "-weird", "2"]));
    ok(&run(&srv, &["--", "put", "--", "--", "3"]));
    ok(&run(&srv, &["put", "neg", "-1"]));
    assert_eq!(ok(&run(&srv, &["get", "--", "--weird"])), "1\n");
    assert_eq!(ok(&run(&srv, &["--", "get", "-weird"])), "2\n");
    assert_eq!(ok(&run(&srv, &["--", "get", "--", "--"])), "3\n");
    assert_eq!(ok(&run(&srv, &["get", "neg"])), "-1\n");
    assert_eq!(ok(&run(&srv, &["get", "--raw", "--raw", "neg"])), "-1");
    // a single-dash word is a key, not an option
    assert_eq!(run(&srv, &["get", "-x"]).code, 1);
    // global options after -- are a command name
    assert_eq!(run(&srv, &["--", "--addr", "x", "ping"]).code, 2);
    // command options before the command
    assert_eq!(run(&srv, &["--raw", "get", "neg"]).code, 2);
    // last --addr wins; last --limit wins
    let dead = dead_addr();
    let good = srv.addr();
    let o = cli(
        &["--addr", &dead, "--addr", &good, "--no-retry", "ping"],
        "",
    );
    assert_eq!(ok(&o), "PONG\n");
    let o = cli(
        &["--addr", &good, "--addr", &dead, "--no-retry", "ping"],
        "",
    );
    assert_eq!(o.code, 3);
    assert_eq!(
        ok(&run(&srv, &["scan", "--limit", "5", "--limit", "1"]))
            .lines()
            .count(),
        1
    );
    // --limit values
    for bad in [
        &["scan", "--limit"][..],
        &["scan", "--limit", "-1"],
        &["scan", "--limit", "x"],
        &["scan", "--limit", "99999999999999999999"],
        &["scan", "a", "--limit", "1"],
    ] {
        assert_eq!(run(&srv, bad).code, 2, "{bad:?}");
    }
}

#[test]
fn addr_flag_overrides_the_environment() {
    let srv = start(false);
    let good = srv.addr();
    let dead = dead_addr();
    let o = cli_bytes(
        &["--addr", &good, "--no-retry", "ping"],
        b"",
        &[("YOUDAHEDB_ADDR", &dead)],
    );
    assert_eq!(ok(&o), "PONG\n");
    let o = cli_bytes(
        &["--addr", &good, "--no-retry", "ping"],
        b"",
        &[("YOUDAHEDB_ADDR", "not an address at all")],
    );
    assert_eq!(ok(&o), "PONG\n");
    let o = cli_bytes(
        &["--addr", &dead, "--no-retry", "ping"],
        b"",
        &[("YOUDAHEDB_ADDR", &good)],
    );
    assert_eq!(o.code, 3, "{}", o.stderr);
}

// ---- scan ----

#[test]
fn scan_limits_and_ranges() {
    let srv = start(false);
    for k in ["a", "b", "c", "d", "e"] {
        ok(&run(&srv, &["put", k, k]));
    }
    assert_eq!(
        ok(&run(&srv, &["scan", "--limit", "1000"])).lines().count(),
        5
    );
    assert_eq!(
        ok(&run(&srv, &["scan", "--limit", "18446744073709551615"]))
            .lines()
            .count(),
        5
    );
    assert_eq!(
        ok(&run(&srv, &["scan", "--limit", "2", "b"])),
        "b\tb\nc\tc\n"
    );
    // start > end and start == end: nothing, and no error
    let o = run(&srv, &["scan", "d", "b"]);
    assert_eq!((o.code, o.stdout.as_str()), (0, ""), "{}", o.stderr);
    let o = run(&srv, &["scan", "c", "c"]);
    assert_eq!((o.code, o.stdout.as_str()), (0, ""), "{}", o.stderr);
    let o = run(&srv, &["--json", "scan", "z"]);
    assert_eq!((o.code, o.stdout.as_str()), (0, ""), "{}", o.stderr);
}

// ---- scripts ----

#[test]
fn a_script_with_crlf_line_endings() {
    let srv = start(false);
    let script = "put a 1\r\nput b \"x y\"\r\nput c 'q'\r\n\r\nget a\r\nget b\r\nget c\r\n";
    let o = run_in(&srv, &[], script.as_bytes());
    assert_eq!(ok(&o), "OK\nOK\nOK\n1\nx y\nq\n");
    // no stray \r stored
    assert_eq!(ok(&run(&srv, &["get", "--raw", "a"])), "1");
    assert_eq!(ok(&run(&srv, &["get", "--raw", "c"])), "q");
}

#[test]
fn empty_and_blank_scripts_succeed_quietly() {
    let srv = start(false);
    for s in ["", "\n", "\n\n   \n\t\n", "\r\n\r\n", "   "] {
        let o = run_in(&srv, &[], s.as_bytes());
        assert_eq!((o.code, o.stdout.as_str()), (0, ""), "{s:?}: {}", o.stderr);
    }
}

#[test]
fn a_script_of_only_comments_succeeds() {
    let srv = start(false);
    let o = run_in(&srv, &[], b"# setup\n\n  # indented\n#\n");
    assert_eq!((o.code, o.stdout.as_str()), (0, ""), "{}", o.stderr);
}

#[test]
fn a_json_script_is_all_ndjson_and_a_missing_key_goes_on() {
    let srv = start(false);
    let o = run_in(
        &srv,
        &["--json"],
        b"put a \"\\e[0m\\u{1F600}\"\nget nope\nget a\nscan --limit 1\ndelete a\nping\n",
    );
    let rows = ndjson(ok(&o));
    assert_eq!(rows.len(), 6, "{}", o.stdout);
    assert_eq!(rows[1].get("value"), &J::Null);
    assert_eq!(rows[2].get("value").str(), "\u{1b}[0m\u{1F600}");
    // the first error stops it, reported as JSON
    let o = run_in(&srv, &["--json"], b"ping\nfrobnicate\nput z 1\n");
    assert_eq!(o.code, 2);
    assert_eq!(ndjson(&o.stdout).len(), 1);
    json_error(&o, "usage");
    assert_eq!(run(&srv, &["get", "z"]).code, 1, "ran past the error");
}

#[test]
fn help_in_a_json_script_keeps_stdout_ndjson() {
    let srv = start(false);
    let o = run_in(&srv, &["--json"], b"ping\nhelp\nping\n");
    ndjson(ok(&o));
}

#[test]
fn line_escapes_at_their_edges() {
    let srv = start(false);
    let o = run_in(
        &srv,
        &[],
        b"put a \"\\u{10FFFF}\\x7f\\x00\"\nput b \"\\u{1F600}\"\nput c \"a\\\\b\"\n",
    );
    assert_eq!(ok(&o), "OK\nOK\nOK\n");
    assert_eq!(
        ok(&run(&srv, &["get", "--raw", "a"])),
        "\u{10FFFF}\u{7f}\u{0}"
    );
    assert_eq!(ok(&run(&srv, &["get", "--raw", "b"])), "\u{1F600}");
    assert_eq!(ok(&run(&srv, &["get", "--raw", "c"])), "a\\b");
    for bad in [
        "put x \"\\u{D800}\"",
        "put x \"\\u{DFFF}\"",
        "put x \"\\u{110000}\"",
        "put x \"\\u{}\"",
        "put x \"\\u{0000041}\"",
        "put x \"\\u0041\"",
        "put x \"\\x80\"",
        "put x \"\\xff\"",
        "put x \"\\x4\"",
        "put x \"\\q\"",
        "put x \"abc\\",
        "put x 'abc",
    ] {
        let o = run_in(&srv, &[], format!("{bad}\nput after 1\n").as_bytes());
        assert_eq!(o.code, 2, "{bad}: {}", o.stderr);
        assert!(o.stdout.is_empty(), "{bad}");
    }
    assert_eq!(run(&srv, &["get", "x"]).code, 1);
    assert_eq!(run(&srv, &["get", "after"]).code, 1);
}

#[test]
fn keys_at_max_key_len_through_a_script() {
    let srv = start(false);
    let key = "k".repeat(MAX_KEY_LEN);
    let o = run_in(&srv, &[], format!("put {key} v\nget {key}\n").as_bytes());
    assert_eq!(ok(&o), "OK\nv\n");
    let o = run_in(&srv, &["--json"], format!("get {key}\n").as_bytes());
    let rows = ndjson(ok(&o));
    assert_eq!(rows[0].get("key").str(), key);
    // the scan cursor past a max-length key
    let o = run_in(&srv, &[], b"put kz 2\n");
    ok(&o);
    let o = run(&srv, &["scan", "k"]);
    let lines: Vec<_> = ok(&o).lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1], "kz\t2");

    let long = "k".repeat(MAX_KEY_LEN + 1);
    let o = run_in(
        &srv,
        &["--json"],
        format!("put {long} v\nput after 1\n").as_bytes(),
    );
    assert_eq!(o.code, 2, "{}", o.stderr);
    json_error(&o, "invalid_input");
    assert_eq!(run(&srv, &["get", "after"]).code, 1);
}

#[test]
fn put_from_stdin_is_refused_in_a_script() {
    let srv = start(false);
    let o = run_in(&srv, &[], b"put k -\nput z 1\n");
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(o.stdout.is_empty());
    assert_eq!(run(&srv, &["get", "k"]).code, 1);
    assert_eq!(run(&srv, &["get", "z"]).code, 1);
    // a quoted "-" is still a dash value; but -- makes "-" a key
    let o = run_in(&srv, &[], b"put -- - dash\nget -- -\n");
    assert_eq!(ok(&o), "OK\ndash\n");
}

#[test]
fn password_from_stdin_refuses_interactive_and_put_dash() {
    let srv = start(true);
    let addr = srv.addr();
    // interactive: stdin is the script, so the password can't come from it
    let o = cli(
        &[
            "--addr",
            &addr,
            "--no-retry",
            "--user",
            "alice",
            "--password-file",
            "-",
        ],
        &format!("{PASSWORD}\nput k v\n"),
    );
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(o.stdout.is_empty());
    let o = cli(
        &[
            "--addr",
            &addr,
            "--no-retry",
            "--json",
            "--user",
            "alice",
            "--password-file",
            "-",
            "put",
            "k",
            "-",
        ],
        &format!("{PASSWORD}\nvalue"),
    );
    assert_eq!(o.code, 2, "{}", o.stderr);
    json_error(&o, "usage");
    // nothing was written either way
    let o = cli_bytes(
        &["--addr", &addr, "--no-retry", "--user", "alice", "get", "k"],
        b"",
        &[("YOUDAHEDB_PASSWORD", PASSWORD)],
    );
    assert_eq!(o.code, 1, "{}", o.stderr);
    // and it works for an ordinary command
    let o = cli(
        &[
            "--addr",
            &addr,
            "--no-retry",
            "--user",
            "alice",
            "--password-file",
            "-",
            "ping",
        ],
        &format!("{PASSWORD}\r\n"),
    );
    // a CRLF password file: `lines()` strips the \r
    assert_eq!(ok(&o), "PONG\n");
}
