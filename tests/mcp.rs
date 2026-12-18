//! youdahedb-mcp end to end (#129): a real server with a users file (one
//! read-write user, one read-only), the built binary driven over pipes the
//! way Claude Code drives it.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::Duration;

use youdaheDB::env::std_env;
use youdaheDB::json::{parse, Value};
use youdaheDB::scram::MIN_ITERATIONS;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);
const PASSWORD: &str = "correct horse";

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Running {
    server: Server,
    dir: TestDir,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.server.shutdown();
    }
}

fn start() -> Running {
    let p = std::env::temp_dir().join(format!(
        "ydb-mcp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    let dir = TestDir(p);
    let engine = Engine::open(dir.0.join("db").to_str().unwrap()).unwrap();
    let env = std_env();
    let mut u = UsersFile::new(&env, MIN_ITERATIONS).unwrap();
    u.set_password(&env, "alice", PASSWORD).unwrap();
    u.set_password(&env, "agent", PASSWORD).unwrap();
    u.set_readonly("agent", true);
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        users: Some(Arc::new(u)),
        ..ServerConfig::default()
    };
    let server = Server::start(engine, &env, cfg).unwrap();
    let pw = dir.0.join("pw");
    write_private(&pw, &format!("{PASSWORD}\n"));
    Running { server, dir }
}

fn write_private(path: &Path, text: &str) {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path).unwrap().write_all(text.as_bytes()).unwrap();
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
}

impl Mcp {
    fn spawn(r: &Running, user: &str, extra: &[&str]) -> Mcp {
        let mut child = Command::new(env!("CARGO_BIN_EXE_youdahedb-mcp"))
            .args(["--addr", &r.server.local_addr().to_string()])
            .args(["--user", user, "--password-file"])
            .arg(r.dir.0.join("pw"))
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        Mcp {
            stdin: child.stdin.take().unwrap(),
            child,
            lines,
            next_id: 1,
        }
    }

    fn send(&mut self, line: &str) {
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(30))
            .expect("an answer within 30 s");
        assert!(!line.contains('\n'));
        parse(&line, Default::default()).unwrap()
    }

    fn request(&mut self, method: &str, params: &str) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#
        ));
        let v = self.recv();
        assert_eq!(v.get("id").unwrap().to_json(), id.to_string());
        v.get("result")
            .unwrap_or_else(|| panic!("{method}: {}", v.to_json()))
            .clone()
    }

    fn call(&mut self, tool: &str, args: &str) -> (bool, Value, String) {
        let r = self.request(
            "tools/call",
            &format!(r#"{{"name":"{tool}","arguments":{args}}}"#),
        );
        let err = r.get("isError") == Some(&Value::Bool(true));
        let Some(Value::Array(content)) = r.get("content") else {
            panic!("no content: {}", r.to_json())
        };
        let Some(Value::String(text)) = content[0].get("text") else {
            panic!()
        };
        let st = r.get("structuredContent").cloned().unwrap_or(Value::Null);
        (err, st, text.clone())
    }

    fn handshake(&mut self) -> Value {
        let init = self.request(
            "initialize",
            r#"{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}"#,
        );
        self.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        init
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn names(tools: &Value) -> Vec<String> {
    let Some(Value::Array(t)) = tools.get("tools") else {
        panic!()
    };
    t.iter()
        .map(|x| match x.get("name") {
            Some(Value::String(n)) => n.clone(),
            _ => panic!(),
        })
        .collect()
}

#[test]
fn an_agent_lists_writes_reads_and_traverses() {
    let r = start();
    let mut m = Mcp::spawn(&r, "alice", &["--allow-writes"]);
    let init = m.handshake();
    assert_eq!(
        init.get("protocolVersion"),
        Some(&Value::String("2025-06-18".into()))
    );
    let tools = names(&m.request("tools/list", "{}"));
    for t in ["list_collections", "traverse", "insert_document", "kv_put"] {
        assert!(tools.contains(&t.to_string()), "{t}");
    }

    let (err, st, _) = m.call("list_collections", "{}");
    assert!(!err);
    assert_eq!(st.get("collections"), Some(&Value::Array(vec![])));

    let (err, _, text) = m.call(
        "insert_document",
        r#"{"collection":"people","id":"ada","document":{"name":"Ada","city":"London"}}"#,
    );
    assert!(!err, "{text}");
    let (err, st, _) = m.call("get_document", r#"{"collection":"people","id":"ada"}"#);
    assert!(!err);
    assert_eq!(
        st.get("document").and_then(|d| d.get("name")),
        Some(&Value::String("Ada".into()))
    );
    let (_, st, _) = m.call("list_collections", "{}");
    assert_eq!(
        st.get("collections"),
        Some(&Value::Array(vec![Value::String("people".into())]))
    );

    for (tool, args) in [
        ("add_node", r#"{"graph":"g","id":"a"}"#),
        (
            "add_node",
            r#"{"graph":"g","id":"b","properties":{"city":"Paris"}}"#,
        ),
        ("add_node", r#"{"graph":"g","id":"c"}"#),
        (
            "add_edge",
            r#"{"graph":"g","src":"a","label":"KNOWS","dst":"b"}"#,
        ),
        (
            "add_edge",
            r#"{"graph":"g","src":"b","label":"KNOWS","dst":"c"}"#,
        ),
    ] {
        let (err, _, text) = m.call(tool, args);
        assert!(!err, "{tool}: {text}");
    }
    let (err, st, text) = m.call(
        "traverse",
        r#"{"graph":"g","start":"a","hops":[{"way":"out","label":"KNOWS"},{"way":"out"}],"mode":"bfs","limits":{"max_visits":1000000}}"#,
    );
    assert!(!err, "{text}");
    let Some(Value::Array(paths)) = st.get("paths") else {
        panic!("{text}")
    };
    let ends: Vec<String> = paths
        .iter()
        .map(|p| match p.get("nodes") {
            Some(Value::Array(n)) => n.last().unwrap().to_json(),
            _ => panic!(),
        })
        .collect();
    assert_eq!(ends, [r#""b""#, r#""c""#]);
    assert_eq!(st.get("truncated"), Some(&Value::Bool(false)));
    // the server clamped what was asked for
    assert_eq!(
        st.get("limits")
            .and_then(|l| l.get("max_visits"))
            .map(|v| v.to_json()),
        Some("100000".into())
    );
    let (err, st, _) = m.call("neighbours", r#"{"graph":"g","id":"b","dir":"in"}"#);
    assert!(!err);
    let Some(Value::Array(edges)) = st.get("edges") else {
        panic!()
    };
    assert_eq!(edges.len(), 1);

    // the process keeps serving after bad input
    m.send("{not json");
    let v = m.recv();
    assert_eq!(
        v.get("error")
            .and_then(|e| e.get("code"))
            .map(|c| c.to_json()),
        Some("-32700".into())
    );
    let (err, _, _) = m.call("kv_get", r#"{"key":"nothing"}"#);
    assert!(!err);
}

#[test]
fn a_read_only_user_is_refused_by_the_server_even_with_allow_writes() {
    let r = start();
    let mut m = Mcp::spawn(&r, "agent", &["--allow-writes"]);
    m.handshake();
    let (err, _, text) = m.call(
        "insert_document",
        r#"{"collection":"people","id":"x","document":{}}"#,
    );
    assert!(err);
    assert!(text.contains("READ_ONLY"), "{text}");
    let (err, _, text) = m.call("kv_put", r#"{"key":"k","value":"v"}"#);
    assert!(err && text.contains("READ_ONLY"), "{text}");
    // reads work on the same session
    let (err, st, text) = m.call("list_collections", "{}");
    assert!(!err, "{text}");
    assert_eq!(st.get("collections"), Some(&Value::Array(vec![])));
}

#[test]
fn without_allow_writes_no_write_tool_is_listed_or_runs() {
    let r = start();
    let mut m = Mcp::spawn(&r, "alice", &[]);
    m.handshake();
    let tools = names(&m.request("tools/list", "{}"));
    assert!(!tools
        .iter()
        .any(|t| t == "insert_document" || t == "kv_put"));
    let (err, _, text) = m.call(
        "insert_document",
        r#"{"collection":"people","id":"x","document":{}}"#,
    );
    assert!(err);
    assert!(text.contains("--allow-writes"), "{text}");
    let (_, st, _) = m.call("get_document", r#"{"collection":"people","id":"x"}"#);
    assert_eq!(st.get("found"), Some(&Value::Bool(false)));
}

#[test]
fn bad_flags_and_password_files_exit_2() {
    let r = start();
    let bin = env!("CARGO_BIN_EXE_youdahedb-mcp");
    let run = |args: &[&str]| Command::new(bin).args(args).output().unwrap();
    let o = run(&["--addr", "10.0.0.1:7878"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("loopback"));
    let o = run(&["--user", "alice"]);
    assert_eq!(o.status.code(), Some(2));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let open = r.dir.0.join("open-pw");
        std::fs::write(&open, "x\n").unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).unwrap();
        let o = run(&["--user", "alice", "--password-file", open.to_str().unwrap()]);
        assert_eq!(o.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&o.stderr).contains("chmod 600"));
    }
    let o = run(&["--version"]);
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("youdahedb-mcp "));
}

// Runs the binary with `args`, feeds it `input`, closes stdin and returns
// (stdout, stderr) once it exits.
fn run_session(args: &[&str], input: &str) -> (String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_youdahedb-mcp"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{o:?}");
    (
        String::from_utf8(o.stdout).unwrap(),
        String::from_utf8(o.stderr).unwrap(),
    )
}

const SESSION: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
    "\n",
    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    "\n",
    r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_collections","arguments":{}}}"#,
    "\n",
    r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_document","arguments":{"collection":"people","id":"ada"}}}"#,
    "\n",
);

fn tool_results(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .map(|l| parse(l, Default::default()).expect("every stdout line is JSON"))
        .filter(|v| matches!(v.get("id"), Some(Value::Number(_))))
        .collect()
}

// The MCP is only a client: without a login, or with a wrong password, a
// server with a users file gives it nothing.
#[test]
fn no_login_or_a_wrong_password_reads_nothing() {
    let r = start();
    let mut c = youdaheDB::client::Client::connect_with(
        r.server.local_addr(),
        youdaheDB::client::Options::new().login("alice", PASSWORD),
    )
    .unwrap();
    c.insert("people", "ada", r#"{"secret":"s3cr3t"}"#).unwrap();
    let addr = r.server.local_addr().to_string();
    let wrong = r.dir.0.join("wrong-pw");
    write_private(&wrong, "not the password\n");
    for args in [
        vec!["--addr", &addr],
        vec![
            "--addr",
            &addr,
            "--user",
            "alice",
            "--password-file",
            wrong.to_str().unwrap(),
        ],
        vec![
            "--addr",
            &addr,
            "--user",
            "mallory",
            "--password-file",
            wrong.to_str().unwrap(),
        ],
    ] {
        let (out, _) = run_session(&args, SESSION);
        assert!(!out.contains("s3cr3t"), "{args:?}: {out}");
        let answers = tool_results(&out);
        assert_eq!(answers.len(), 3, "{out}");
        for v in &answers[1..] {
            let res = v.get("result").expect("a tool result");
            assert_eq!(
                res.get("isError"),
                Some(&Value::Bool(true)),
                "{args:?}: {out}"
            );
        }
    }
}

// stdio hygiene: stdout carries JSON-RPC lines and nothing else, even when
// the server is down and the input is junk; the logs go to stderr.
#[test]
fn stdout_is_only_json_rpc_and_logs_go_to_stderr() {
    // a port nothing listens on
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    let input = format!(
        "garbage\n{}\n{SESSION}{{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{{\"name\":\"nope\"}}}}\n",
        "x".repeat(youdaheDB::mcp::MAX_LINE + 10)
    );
    let (out, err) = run_session(&["--addr", &addr], &input);
    let mut n = 0;
    for line in out.lines() {
        let v = parse(line, Default::default()).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        assert_eq!(
            v.get("jsonrpc"),
            Some(&Value::String("2.0".into())),
            "{line}"
        );
        n += 1;
    }
    // garbage, the long line, initialize, two tool calls, the unknown tool
    assert_eq!(n, 6, "{out}");
    assert!(out.ends_with('\n'));
    assert!(err.contains("youdahedb-mcp"), "{err}");
    assert!(err.contains("dropped a line"), "{err}");
}
