//! youdahedb-cli (#21), run as a process against an in-process server or a
//! fake one.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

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
            "ydb-cli-{}-{}",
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
    dir: TestDir,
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
        dir,
    }
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn cli(args: &[&str], stdin: &str) -> Out {
    cli_env(args, stdin, &[])
}

fn cli_env(args: &[&str], stdin: &str, env: &[(&str, &str)]) -> Out {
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
    // the cli may exit without reading stdin: a broken pipe here is fine
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let o = child.wait_with_output().unwrap();
    Out {
        code: o.status.code().expect("exited, not killed"),
        stdout: String::from_utf8(o.stdout).unwrap(),
        stderr: String::from_utf8(o.stderr).unwrap(),
    }
}

/// The cli against `srv`, no retries.
fn run(srv: &Running, args: &[&str]) -> Out {
    let addr = srv.addr();
    let mut a = vec!["--addr", addr.as_str(), "--no-retry"];
    a.extend_from_slice(args);
    cli(&a, "")
}

fn ok(o: &Out) -> &str {
    assert_eq!(o.code, 0, "stderr: {}", o.stderr);
    &o.stdout
}

// ---- one-shot ----

#[test]
fn every_command_in_human_form() {
    let srv = start(false);
    assert_eq!(ok(&run(&srv, &["ping"])), "PONG\n");
    assert_eq!(ok(&run(&srv, &["put", "a", "hello world"])), "OK\n");
    run(&srv, &["put", "b", "2"]);
    run(&srv, &["put", "c", "3"]);
    assert_eq!(ok(&run(&srv, &["get", "a"])), "hello world\n");
    assert_eq!(ok(&run(&srv, &["scan"])), "a\thello world\nb\t2\nc\t3\n");
    assert_eq!(ok(&run(&srv, &["scan", "b"])), "b\t2\nc\t3\n");
    assert_eq!(
        ok(&run(&srv, &["scan", "a", "c"])),
        "a\thello world\nb\t2\n"
    );
    assert_eq!(
        ok(&run(&srv, &["scan", "--limit", "1"])),
        "a\thello world\n"
    );
    assert_eq!(ok(&run(&srv, &["delete", "a"])), "OK\n");
    let o = run(&srv, &["get", "a"]);
    assert_eq!((o.code, o.stdout.as_str()), (1, ""));
}

#[test]
fn every_command_in_json() {
    let srv = start(false);
    assert_eq!(ok(&run(&srv, &["--json", "ping"])), "{\"ok\":true}\n");
    assert_eq!(
        ok(&run(&srv, &["--json", "put", "k", "v\"q"])),
        "{\"ok\":true}\n"
    );
    assert_eq!(
        ok(&run(&srv, &["--json", "get", "k"])),
        "{\"key\":\"k\",\"value\":\"v\\\"q\"}\n"
    );
    assert_eq!(
        ok(&run(&srv, &["--json", "scan"])),
        "{\"key\":\"k\",\"value\":\"v\\\"q\"}\n"
    );
    let o = run(&srv, &["--json", "get", "nope"]);
    assert_eq!(o.code, 1);
    assert_eq!(o.stdout, "{\"key\":\"nope\",\"value\":null}\n");
    assert_eq!(
        ok(&run(&srv, &["--json", "delete", "k"])),
        "{\"ok\":true}\n"
    );
}

#[test]
fn control_characters_are_escaped_unless_raw() {
    let srv = start(false);
    let nasty = "a\u{1b}[2Jb\tc\nd\\e\u{0}f\u{202e}g";
    // a NUL can't go through argv: send the value on stdin
    let addr = srv.addr();
    ok(&cli(
        &["--addr", &addr, "--no-retry", "put", "k", "-"],
        nasty,
    ));
    assert_eq!(
        ok(&run(&srv, &["get", "k"])),
        "a\\e[2Jb\\tc\\nd\\\\e\\u{0}f\\u{202e}g\n"
    );
    assert_eq!(ok(&run(&srv, &["get", "--raw", "k"])), nasty);
    assert_eq!(
        ok(&run(&srv, &["--json", "get", "k"])),
        "{\"key\":\"k\",\"value\":\"a\\u001b[2Jb\\tc\\nd\\\\e\\u0000f\\u202eg\"}\n"
    );
}

#[test]
fn values_from_stdin_are_exact() {
    let srv = start(false);
    let addr = srv.addr();
    let base = ["--addr", addr.as_str(), "--no-retry"];
    let o = cli(
        &[&base[..], &["put", "k", "-"]].concat(),
        "line one\nline two\n",
    );
    ok(&o);
    assert_eq!(
        ok(&run(&srv, &["get", "--raw", "k"])),
        "line one\nline two\n"
    );
    let big = "x".repeat(wire::MAX_VALUE_LEN);
    ok(&cli(&[&base[..], &["put", "big", "-"]].concat(), &big));
    assert_eq!(ok(&run(&srv, &["get", "--raw", "big"])).len(), big.len());
    let o = cli(&[&base[..], &["put", "big", "-"]].concat(), &(big + "x"));
    assert_eq!(o.code, 2, "{}", o.stderr);
}

#[test]
fn arguments_may_start_with_a_dash() {
    let srv = start(false);
    ok(&run(&srv, &["put", "counter", "-1"]));
    assert_eq!(ok(&run(&srv, &["get", "counter"])), "-1\n");
    ok(&run(&srv, &["put", "--", "--odd", "v"]));
    assert_eq!(ok(&run(&srv, &["get", "--", "--odd"])), "v\n");
    assert_eq!(ok(&run(&srv, &["get", "--raw", "--", "--odd"])), "v");
}

#[test]
fn usage_errors_exit_2() {
    let srv = start(false);
    for args in [
        &["frobnicate"][..],
        &["get"],
        &["get", "a", "b"],
        &["get", "--bogus", "k"],
        &["scan", "--limit", "0"],
        &["scan", "a", "b", "c"],
        &["--timeout", "soon", "ping"],
        &["--addr"],
        &["--bogus", "ping"],
        &["--password-file", "/x", "ping"],
    ] {
        let o = run(&srv, args);
        assert_eq!(o.code, 2, "{args:?}: {}", o.stderr);
        assert!(o.stderr.starts_with("youdahedb-cli: "), "{args:?}");
    }
    let o = run(&srv, &["--json", "frobnicate"]);
    assert_eq!(o.code, 2);
    assert!(
        o.stderr
            .starts_with("{\"error\":{\"kind\":\"usage\",\"exit\":2,\"server_code\":null,"),
        "{}",
        o.stderr
    );
}

#[test]
fn help_and_version() {
    let o = cli(&["--help"], "");
    assert_eq!(o.code, 0);
    assert!(o.stdout.contains("exit codes:"));
    let o = cli(&["--version"], "");
    assert!(o.stdout.starts_with("youdahedb-cli "));
}

// ---- connections and logins ----

#[test]
fn nothing_listening_exits_3() {
    // port 1 (tcpmux) is privileged and unused: nothing else in the test
    // run can bind it, unlike a port freed a moment ago
    let o = cli(&["--addr", "127.0.0.1:1", "--no-retry", "ping"], "");
    assert_eq!(o.code, 3, "{}", o.stderr);
}

#[test]
fn a_server_that_never_answers_exits_3() {
    // accepted by the kernel's backlog, never by anyone
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let o = cli(
        &["--addr", &addr, "--no-retry", "--timeout", "200ms", "ping"],
        "",
    );
    assert_eq!(o.code, 3, "{}", o.stderr);
    drop(l);
}

// `mode` only means something on unix
fn password_file(dir: &TestDir, mode: u32) -> String {
    let p = dir.0.join(format!("pw-{mode:o}"));
    std::fs::write(&p, format!("{PASSWORD}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    p.to_str().unwrap().to_string()
}

#[test]
fn logins_by_file_env_and_stdin() {
    let srv = start(true);
    let pw = password_file(&srv.dir, 0o600);
    ok(&run(
        &srv,
        &["--user", "alice", "--password-file", &pw, "put", "k", "v"],
    ));
    let addr = srv.addr();
    let o = cli_env(
        &["--addr", &addr, "--no-retry", "--user", "alice", "get", "k"],
        "",
        &[("YOUDAHEDB_PASSWORD", PASSWORD)],
    );
    assert_eq!(ok(&o), "v\n");
    let o = cli(
        &[
            "--addr",
            &addr,
            "--no-retry",
            "--user",
            "alice",
            "--password-file",
            "-",
            "get",
            "k",
        ],
        &format!("{PASSWORD}\n"),
    );
    assert_eq!(ok(&o), "v\n");
}

#[test]
fn login_failures_exit_4() {
    let srv = start(true);
    let addr = srv.addr();
    // wrong password
    let o = cli_env(
        &["--addr", &addr, "--no-retry", "--user", "alice", "ping"],
        "",
        &[("YOUDAHEDB_PASSWORD", "wrong")],
    );
    assert_eq!(o.code, 4, "{}", o.stderr);
    // no login against a server with users
    let o = run(&srv, &["ping"]);
    assert_eq!(o.code, 4, "{}", o.stderr);
    let o = run(&srv, &["--json", "ping"]);
    assert!(
        o.stderr
            .starts_with("{\"error\":{\"kind\":\"auth\",\"exit\":4,\"server_code\":6,"),
        "{}",
        o.stderr
    );
}

#[cfg(unix)] // file modes
#[test]
fn a_password_file_others_can_read_is_refused() {
    let srv = start(true);
    let pw = password_file(&srv.dir, 0o644);
    let o = run(&srv, &["--user", "alice", "--password-file", &pw, "ping"]);
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("chmod 600"), "{}", o.stderr);
    // no password at all
    let o = run(&srv, &["--user", "alice", "ping"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
}

// ---- fake servers ----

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

fn welcome_then(mut s: TcpStream, answer: impl Fn(u32) -> Vec<u8>) {
    let f = wire::read_frame(&mut s, MAX_FRAME).unwrap();
    assert!(matches!(
        Request::decode(f.kind, &f.body),
        Ok(Request::Hello { .. })
    ));
    let _ = s.write_all(
        &Response::Welcome {
            version: 1,
            capabilities: 0,
        }
        .encode(f.id),
    );
    if let Ok(f) = wire::read_frame(&mut s, MAX_FRAME) {
        let _ = s.write_all(&answer(f.id));
    }
    let _ = s.read(&mut [0u8; 64]);
}

#[test]
fn busy_and_shutting_down_exit_3() {
    for code in [ErrorCode::BUSY, ErrorCode::SHUTTING_DOWN] {
        let addr = fake(move |s| {
            welcome_then(s, |id| {
                Response::Error {
                    code,
                    message: "later".into(),
                }
                .encode(id)
            })
        });
        let o = cli(&["--addr", &addr, "--no-retry", "ping"], "");
        assert_eq!(o.code, 3, "{code:?}: {}", o.stderr);
    }
}

#[test]
fn a_server_error_exits_5() {
    for code in [ErrorCode::ENGINE, ErrorCode::TOO_LARGE, ErrorCode(999)] {
        let addr = fake(move |s| {
            welcome_then(s, |id| {
                Response::Error {
                    code,
                    message: "no".into(),
                }
                .encode(id)
            })
        });
        let o = cli(&["--addr", &addr, "--no-retry", "put", "k", "v"], "");
        assert_eq!(o.code, 5, "{code:?}: {}", o.stderr);
    }
}

#[test]
fn garbage_from_the_server_exits_6() {
    let addr = fake(|s| welcome_then(s, |_| vec![2, 0, 0, 0, 0, 0]));
    let o = cli(&["--addr", &addr, "--no-retry", "ping"], "");
    assert_eq!(o.code, 6, "{}", o.stderr);
}

// ---- interactive and scripts ----

#[test]
fn a_script_on_stdin_runs_in_order() {
    let srv = start(false);
    let addr = srv.addr();
    let script = "put a 1\nput \"two words\" \"x\\ty\"\nput 'lit\\n' 3\n\nget a\nget missing\n\
                  get \"two words\"\nscan\nhelp\nquit\nput never 1\n";
    let o = cli(&["--addr", &addr, "--no-retry"], script);
    assert_eq!(o.code, 0, "{}", o.stderr);
    let mut lines = o.stdout.lines();
    assert_eq!(lines.next(), Some("OK"));
    assert_eq!(lines.next(), Some("OK"));
    assert_eq!(lines.next(), Some("OK"));
    assert_eq!(lines.next(), Some("1"));
    assert_eq!(
        lines.next(),
        Some("(nil)"),
        "a missing key doesn't stop a script"
    );
    assert_eq!(lines.next(), Some("x\\ty"));
    assert_eq!(lines.next(), Some("a\t1"));
    assert_eq!(lines.next(), Some("lit\\\\n\t3"));
    assert_eq!(lines.next(), Some("two words\tx\\ty"));
    assert!(o.stdout.contains("exit codes:"), "help printed");
    // quit stops the script
    assert_eq!(run(&srv, &["get", "never"]).code, 1);
}

#[test]
fn a_script_stops_at_its_first_error() {
    let srv = start(false);
    let addr = srv.addr();
    for (script, code) in [
        ("put a 1\nbogus\nput b 2\n", 2),
        ("put a 1\nput \"open 1\nput b 2\n", 2),
        ("put a 1\nput k \"\\xff\"\nput b 2\n", 2),
        ("put a 1\nput k -\nput b 2\n", 2),
    ] {
        let o = cli(&["--addr", &addr, "--no-retry"], script);
        assert_eq!(o.code, code, "{script:?}: {}", o.stderr);
        assert_eq!(o.stdout, "OK\n", "{script:?}");
    }
    assert_eq!(run(&srv, &["get", "b"]).code, 1);
}

#[test]
fn interactive_escapes() {
    let srv = start(false);
    let addr = srv.addr();
    let script = "put k \"\\e[1m\\u{1F600}\\x41\\\"\\\\\"\n";
    ok(&cli(&["--addr", &addr, "--no-retry"], script));
    assert_eq!(
        ok(&run(&srv, &["get", "--raw", "k"])),
        "\u{1b}[1m\u{1F600}A\"\\"
    );
}

#[test]
fn a_closed_pipe_is_not_an_error() {
    let srv = start(false);
    let addr = srv.addr();
    let script: String = (0..3000)
        .map(|i| format!("put k{i:05} {}\n", "v".repeat(100)))
        .collect();
    ok(&cli(&["--addr", &addr, "--no-retry"], &script));
    let mut child = Command::new(env!("CARGO_BIN_EXE_youdahedb-cli"))
        .args(["--addr", &addr, "--no-retry", "scan"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // read a little, then hang up, like `| head -1`
    let mut first = [0u8; 16];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut first)
        .unwrap();
    drop(child.stdout.take());
    let o = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn a_scan_walks_every_page() {
    let srv = start(false);
    let addr = srv.addr();
    let script: String = (0..2500).map(|i| format!("put k{i:05} v\n")).collect();
    ok(&cli(&["--addr", &addr, "--no-retry"], &script));
    assert_eq!(ok(&run(&srv, &["scan"])).lines().count(), 2500);
    assert_eq!(
        ok(&run(&srv, &["scan", "--limit", "1500", "k00100"]))
            .lines()
            .count(),
        1500
    );
}

#[test]
fn timeout_durations() {
    let srv = start(false);
    for t in ["500ms", "2s", "1m"] {
        ok(&run(&srv, &["--timeout", t, "ping"]));
    }
    for t in ["0s", "5", "5h", "-1s"] {
        assert_eq!(run(&srv, &["--timeout", t, "ping"]).code, 2, "{t}");
    }
}

#[test]
fn the_address_can_come_from_the_environment() {
    let srv = start(false);
    let addr = srv.addr();
    let o = cli_env(&["--no-retry", "ping"], "", &[("YOUDAHEDB_ADDR", &addr)]);
    assert_eq!(ok(&o), "PONG\n");
}

#[test]
fn a_script_whose_reader_goes_away_fails() {
    // `youdahedb-cli < load.txt | grep -m1 x`: grep leaves, and the rest of
    // the script must not look like it ran
    let srv = start(false);
    let addr = srv.addr();
    let script: String = (0..20_000).map(|i| format!("put k{i:05} v\n")).collect();
    let mut child = Command::new(env!("CARGO_BIN_EXE_youdahedb-cli"))
        .args(["--addr", &addr, "--no-retry"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let feeder = std::thread::spawn(move || {
        let _ = stdin.write_all(script.as_bytes());
    });
    let mut first = [0u8; 3];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut first)
        .unwrap();
    drop(child.stdout.take());
    let o = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    assert_eq!(
        o.status.code(),
        Some(141),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(run(&srv, &["get", "k19999"]).code, 1, "the script stopped");
}

// ---- documents (#127) ----

#[test]
fn documents_from_the_command_line() {
    let srv = start(false);
    let addr = srv.addr();
    assert_eq!(
        ok(&run(
            &srv,
            &["doc", "insert", "users", "ada", r#"{ "name": "Ada" }"#]
        )),
        "OK\n"
    );
    let dup = run(&srv, &["doc", "insert", "users", "ada", "{}"]);
    assert_eq!(dup.code, 7, "{}", dup.stderr);
    assert_eq!(
        ok(&run(&srv, &["doc", "get", "users", "ada"])),
        "{\"name\":\"Ada\"}\n"
    );
    assert_eq!(run(&srv, &["doc", "get", "users", "nobody"]).code, 1);
    assert_eq!(
        ok(&run(
            &srv,
            &["doc", "patch", "users", "ada", r#"{"age":36}"#]
        )),
        "{\"name\":\"Ada\",\"age\":36}\n"
    );
    assert_eq!(run(&srv, &["doc", "replace", "users", "zed", "{}"]).code, 1);
    assert_eq!(run(&srv, &["doc", "patch", "users", "zed", "{}"]).code, 1);
    // the JSON from stdin, with a string that needs escapes
    let o = cli(
        &[
            "--addr",
            &addr,
            "--no-retry",
            "doc",
            "upsert",
            "users",
            "zed",
            "-",
        ],
        "{\"bio\":\"line1\\nline2 \u{202e}evil\"}",
    );
    assert_eq!(ok(&o), "OK\n");
    // still JSON, with the bidi override escaped
    assert_eq!(
        ok(&run(&srv, &["doc", "get", "users", "zed"])),
        "{\"bio\":\"line1\\nline2 \\u202eevil\"}\n"
    );
    assert_eq!(
        ok(&run(&srv, &["doc", "list", "users"])),
        "ada\t{\"name\":\"Ada\",\"age\":36}\nzed\t{\"bio\":\"line1\\nline2 \\u202eevil\"}\n"
    );
    assert_eq!(
        ok(&run(&srv, &["doc", "list", "--limit", "1", "users"])),
        "ada\t{\"name\":\"Ada\",\"age\":36}\n"
    );
    assert_eq!(ok(&run(&srv, &["collections"])), "users\n");
    assert_eq!(
        ok(&run(&srv, &["--json", "doc", "get", "users", "ada"])),
        "{\"collection\":\"users\",\"id\":\"ada\",\"doc\":{\"name\":\"Ada\",\"age\":36}}\n"
    );
    assert_eq!(
        ok(&run(&srv, &["--json", "collections"])),
        "{\"collection\":\"users\"}\n"
    );
    assert_eq!(ok(&run(&srv, &["doc", "delete", "users", "zed"])), "OK\n");
    assert_eq!(run(&srv, &["doc", "delete", "users", "zed"]).code, 1);
    // bad input
    let bad = run(&srv, &["doc", "insert", "users", "x", "[1]"]);
    assert_eq!(bad.code, 5, "{}", bad.stderr);
    assert!(bad.stderr.contains("object"), "{}", bad.stderr);
    assert_eq!(run(&srv, &["doc", "insert", "bad name", "x", "{}"]).code, 2);
    assert_eq!(run(&srv, &["doc"]).code, 2);
    assert_eq!(run(&srv, &["doc", "frob", "a"]).code, 2);
    assert_eq!(run(&srv, &["doc", "get", "users"]).code, 2);
    // interactive
    let o = cli(
        &["--addr", &addr, "--no-retry"],
        "doc insert notes n1 \"{\\\"t\\\":1}\"\ndoc get notes n1\ndoc get notes n2\ncollections\n",
    );
    assert_eq!(ok(&o), "OK\n{\"t\":1}\n(nil)\nnotes\nusers\n");
}

#[test]
fn indexes_and_find_from_the_command_line() {
    let srv = start(false);
    for (id, doc) in [
        ("ada", r#"{"age":36,"city":"London"}"#),
        ("bob", r#"{"age":17,"city":"Paris"}"#),
        ("cy", r#"{"age":52,"city":"London"}"#),
    ] {
        ok(&run(&srv, &["doc", "insert", "users", id, doc]));
    }
    assert_eq!(ok(&run(&srv, &["index", "create", "users", "age"])), "OK\n");
    assert_eq!(
        ok(&run(&srv, &["index", "create", "users", "city"])),
        "OK\n"
    );
    assert_eq!(run(&srv, &["index", "create", "users", "age"]).code, 7);
    let t = std::time::Instant::now();
    loop {
        let o = ok(&run(&srv, &["index", "list", "users"])).to_string();
        if o == "age\tready\ncity\tready\n" {
            break;
        }
        assert!(t.elapsed() < std::time::Duration::from_secs(30), "{o}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let find = |args: &[&str]| {
        let mut a = vec!["doc", "find", "users"];
        a.extend_from_slice(args);
        ok(&run(&srv, &a))
            .lines()
            .map(|l| l.split('\t').next().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(find(&["city", "=", "London"]), ["ada", "cy"]);
    assert_eq!(find(&["city", "eq", "\"London\""]), ["ada", "cy"]);
    assert_eq!(find(&["age", "gt", "18"]), ["ada", "cy"]);
    assert_eq!(find(&["age", ">=", "17", "<", "40"]), ["bob", "ada"]);
    assert_eq!(
        ok(&run(
            &srv,
            &["doc", "find", "--limit", "1", "users", "age", "gte", "0"]
        )),
        "bob\t{\"age\":17,\"city\":\"Paris\"}\n"
    );
    assert_eq!(
        ok(&run(
            &srv,
            &["--json", "doc", "find", "users", "age", "=", "36"]
        )),
        "{\"id\":\"ada\",\"doc\":{\"age\":36,\"city\":\"London\"}}\n"
    );
    assert_eq!(
        ok(&run(&srv, &["--json", "index", "list", "users"])),
        "{\"path\":\"age\",\"index\":{\"state\":\"ready\"}}\n{\"path\":\"city\",\"index\":{\"state\":\"ready\"}}\n"
    );
    // no index; bad operators and shapes
    assert_eq!(
        run(&srv, &["doc", "find", "users", "name", "=", "x"]).code,
        1
    );
    for bad in [
        &["doc", "find", "users", "age", "~", "1"][..],
        &["doc", "find", "users", "age", "=", "1", "=", "2"],
        &["doc", "find", "users", "age", ">", "1", ">", "2"],
        &["doc", "find", "users", "age"],
        &["index", "make", "users", "age"],
    ] {
        assert_eq!(run(&srv, bad).code, 2, "{bad:?}");
    }
    assert_eq!(ok(&run(&srv, &["index", "drop", "users", "city"])), "OK\n");
    assert_eq!(run(&srv, &["index", "drop", "users", "nope"]).code, 1);
}
