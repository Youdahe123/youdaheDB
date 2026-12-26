//! Read-only users (#129): the server refuses every write a read-only user
//! sends, without running it, and keeps the connection open; reads work,
//! and a read-write user is unaffected. Also the binary's --read-only.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use youdaheDB::client::{Batch, Client, Error, FindCond, Options};
use youdaheDB::env::{std_env, EnvRef};
use youdaheDB::graph::Dir;
use youdaheDB::scram::MIN_ITERATIONS;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::ErrorCode;
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> TestDir {
        let p = std::env::temp_dir().join(format!(
            "ydb-readonly-{}-{}",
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

impl Drop for Running {
    fn drop(&mut self) {
        self.server.shutdown();
    }
}

fn start() -> Running {
    let dir = TestDir::new();
    let engine = Engine::open(dir.0.join("db").to_str().unwrap()).unwrap();
    let mut u = UsersFile::new(&env(), MIN_ITERATIONS).unwrap();
    u.set_password(&env(), "alice", PASSWORD).unwrap();
    u.set_password(&env(), "agent", PASSWORD).unwrap();
    assert!(u.set_readonly("agent", true));
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        users: Some(Arc::new(u)),
        ..ServerConfig::default()
    };
    Running {
        server: Server::start(engine, &env(), cfg).unwrap(),
        _dir: dir,
    }
}

fn login(r: &Running, user: &str) -> Client {
    Client::connect_with(r.server.local_addr(), Options::new().login(user, PASSWORD)).unwrap()
}

fn read_only<T: std::fmt::Debug>(what: &str, r: Result<T, Error>) {
    match r {
        Err(Error::Server { code, message }) => {
            assert_eq!(code, ErrorCode::READ_ONLY, "{what}: {message}");
            assert!(message.contains("read-only"), "{what}: {message}");
        }
        other => panic!("{what}: expected READ_ONLY, got {other:?}"),
    }
}

#[test]
fn a_read_only_user_can_read_but_every_write_is_refused() {
    let r = start();
    // data to read, written by the read-write user
    let mut rw = login(&r, "alice");
    rw.put("k", "v").unwrap();
    rw.insert("people", "ada", r#"{"name":"Ada","age":36}"#)
        .unwrap();
    rw.create_index("people", "age").unwrap();
    rw.add_node("g", "a", "{}").unwrap();
    rw.add_node("g", "b", "{}").unwrap();
    rw.add_edge("g", "a", "KNOWS", "b", "{}").unwrap();

    let mut ro = login(&r, "agent");
    read_only("put", ro.put("k", "new"));
    read_only("delete", ro.delete("k"));
    let mut batch = Batch::new();
    batch.put("k", "new").upsert("people", "bob", "{}");
    read_only("batch", ro.write(&batch));
    read_only("insert", ro.insert("people", "bob", "{}"));
    read_only("replace", ro.replace("people", "ada", "{}"));
    read_only("upsert", ro.upsert("people", "ada", "{}"));
    read_only("patch", ro.patch("people", "ada", r#"{"age":1}"#));
    read_only("delete_doc", ro.delete_doc("people", "ada"));
    read_only("create_index", ro.create_index("people", "name"));
    read_only("drop_index", ro.drop_index("people", "age"));
    read_only("add_node", ro.add_node("g", "c", "{}"));
    read_only("remove_node", ro.remove_node("g", "a"));
    read_only("add_edge", ro.add_edge("g", "b", "KNOWS", "a", "{}"));
    read_only("remove_edge", ro.remove_edge("g", "a", "KNOWS", "b"));
    // the connection stayed open through all of it
    assert!(ro.is_connected());

    // nothing ran
    assert_eq!(ro.get("k").unwrap().as_deref(), Some("v"));
    assert_eq!(
        ro.get_doc("people", "ada").unwrap().as_deref(),
        Some(r#"{"name":"Ada","age":36}"#)
    );
    assert_eq!(ro.get_doc("people", "bob").unwrap(), None);
    let idx = ro.indexes("people").unwrap();
    assert_eq!(idx.len(), 1, "{idx:?}");
    assert_eq!(ro.node("g", "c").unwrap(), None);
    assert!(ro.edge("g", "a", "KNOWS", "b").unwrap().is_some());
    assert!(ro.edge("g", "b", "KNOWS", "a").unwrap().is_none());

    // every read works
    ro.ping().unwrap();
    assert_eq!(ro.scan_page(None, None, 10).unwrap().rows.len(), 1);
    assert_eq!(ro.doc_page("people", None, 10).unwrap().rows.len(), 1);
    assert_eq!(ro.collections().unwrap(), ["people"]);
    assert_eq!(ro.graphs().unwrap(), ["g"]);
    assert_eq!(ro.nodes_page("g", None, 10).unwrap().rows.len(), 2);
    let out = ro
        .neighbours_page("g", "a", Dir::Out, None, None, 10)
        .unwrap();
    assert_eq!(out.rows.len(), 1);
    // FIND may wait for the index to be ready
    let mut found = None;
    for _ in 0..200 {
        match ro.find_page("people", "age", &FindCond::Eq("36".into()), None, 10) {
            Ok(p) => {
                found = Some(p);
                break;
            }
            Err(e) if e.code() == Some(ErrorCode::INDEX_BUILDING) => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(found.unwrap().rows.len(), 1);
    assert!(ro.is_connected());

    // the read-write user is unaffected
    rw.put("k", "w").unwrap();
    rw.delete_doc("people", "ada").unwrap();
    rw.remove_node("g", "a").unwrap();
    assert_eq!(ro.get("k").unwrap().as_deref(), Some("w"));
}

// SQL (0x30) can write, so a read-only user may only SELECT; anything that
// doesn't start with SELECT is refused before the parser runs.
#[test]
fn a_read_only_user_can_select_but_not_write_through_sql() {
    let r = start();
    let mut rw = login(&r, "alice");
    rw.sql("CREATE TABLE t (id TEXT PRIMARY KEY, name TEXT)", "[]")
        .unwrap();
    rw.sql("INSERT INTO t (id,name) VALUES ('a','Ada')", "[]")
        .unwrap();

    let mut ro = login(&r, "agent");
    read_only(
        "create",
        ro.sql("CREATE TABLE u (id TEXT PRIMARY KEY)", "[]"),
    );
    read_only(
        "insert",
        ro.sql("INSERT INTO t (id,name) VALUES ('b','B')", "[]"),
    );
    read_only(
        "lower",
        ro.sql(" \n\tinsert into t (id,name) VALUES ('b','B')", "[]"),
    );
    read_only(
        "update",
        ro.sql("UPDATE t SET name = 'x' WHERE id = 'a'", "[]"),
    );
    read_only("delete", ro.sql("DELETE FROM t WHERE id = 'a'", "[]"));
    // not the SELECT keyword, so a write as far as the gate knows
    read_only("selectx", ro.sql("SELECTX * FROM t", "[]"));
    read_only(
        "junk",
        ro.sql("-- SELECT\nDELETE FROM t WHERE id = 'a'", "[]"),
    );
    // a SELECT with garbage after it passes the keyword pre-filter and is
    // then refused cleanly by the parser; the connection stays usable
    for junk in [
        "SELECT * FROM t; DELETE FROM t WHERE id = 'a'",
        "SELECT * FROM t ; garbage",
        "SELECT",
    ] {
        match ro.sql(junk, "[]") {
            Err(Error::Server { code, .. }) => {
                assert_eq!(code, ErrorCode::BAD_REQUEST, "{junk}")
            }
            other => panic!("{junk}: expected BAD_REQUEST, got {other:?}"),
        }
    }
    assert!(ro.is_connected());

    let rows = ro.sql("\n  select * FROM t", "[]").unwrap();
    assert!(rows.contains("Ada"), "{rows}");
    let rows = ro
        .sql("SELECT name FROM t WHERE id = ?", r#"["a"]"#)
        .unwrap();
    assert!(rows.contains("Ada"), "{rows}");
    // nothing ran
    let rows = rw.sql("SELECT * FROM t", "[]").unwrap();
    assert!(rows.contains("Ada") && !rows.contains("\"x\""), "{rows}");
    assert!(!rows.contains("\"B\""), "{rows}");
    assert!(rw.sql("SELECT * FROM u", "[]").is_err());
}

fn add_user(file: &str, name: &str, extra: &[&str]) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
        .args(["--users-file", file, "--add-user", name])
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{PASSWORD}\n").as_bytes());
    child.wait_with_output().unwrap()
}

#[test]
fn add_user_read_only_from_the_command_line() {
    let d = TestDir::new();
    let file = d.0.join("users");
    let f = file.to_str().unwrap();
    let out = add_user(f, "agent", &["--read-only", "--iterations", "4096"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("added user agent (read-only)"));
    let out = add_user(f, "alice", &[]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("added user alice (read-write)"));
    let u = UsersFile::load(&env(), &file).unwrap();
    assert!(u.is_readonly("agent") && !u.is_readonly("alice"));
    // updating without --read-only makes the user read-write, and back
    add_user(f, "agent", &[]);
    assert!(!UsersFile::load(&env(), &file).unwrap().is_readonly("agent"));
    add_user(f, "agent", &["--read-only"]);
    assert!(UsersFile::load(&env(), &file).unwrap().is_readonly("agent"));
    // --read-only means nothing without --add-user
    let out = Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
        .args(["--users-file", f, "--remove-user", "agent", "--read-only"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--read-only only goes with"));
}
