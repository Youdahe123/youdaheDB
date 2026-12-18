// QA for the #167 log review fixes (4a4f55a): a closed stderr never panics
// the server, a Display that logs can't deadlock the logger, and every JSON
// string escapes C0/C1 controls, DEL and U+2028/2029 yet parses back exactly.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use youdaheDB::client::Client;
use youdaheDB::json::{self, Limits, Value};
use youdaheDB::log::{Format, Level, Logger};
use youdaheDB::Engine;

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

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

// ---- formatting outside the lock ----

static REENTRANT: OnceLock<Logger> = OnceLock::new();

struct LogsWhileFormatting;

impl std::fmt::Display for LogsWhileFormatting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        REENTRANT.get().unwrap().log(
            Duration::ZERO,
            Level::Warn,
            "inner",
            format_args!("from inside Display"),
        );
        f.write_str("outer value")
    }
}

#[test]
fn a_display_that_logs_does_not_deadlock_the_logger() {
    let out = Captured::default();
    REENTRANT.get_or_init(|| Logger::new(Box::new(out.clone())));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        REENTRANT.get().unwrap().log(
            Duration::ZERO,
            Level::Warn,
            "outer",
            format_args!("{}", LogsWhileFormatting),
        );
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("logging from inside a Display deadlocked the logger");
    let text = out.text();
    assert!(text.contains("from inside Display"), "{text}");
    assert!(text.contains("outer value"), "{text}");
    assert_eq!(text.lines().count(), 2, "{text}");
}

// ---- escaping ----

fn must_escape(c: char) -> bool {
    (c as u32) < 0x20 || ('\u{7f}'..='\u{9f}').contains(&c) || c == '\u{2028}' || c == '\u{2029}'
}

#[test]
fn every_control_and_line_separator_is_escaped_and_round_trips() {
    let mut msg: String = (0u32..=0xa0).filter_map(char::from_u32).collect();
    msg.push_str("\u{2027}\u{2028}\u{2029}\u{202a}\u{feff}\u{10ffff} \"\\ end");
    for format in [Format::Json, Format::Text] {
        let out = Captured::default();
        let log = Logger::new(Box::new(out.clone()));
        log.set_format(format);
        log.log(Duration::ZERO, Level::Error, "m", format_args!("{msg}"));
        let line = out.text();
        assert!(line.ends_with('\n'));
        let body = &line[..line.len() - 1];
        let bad: Vec<_> = body.chars().filter(|&c| must_escape(c)).collect();
        assert!(bad.is_empty(), "{format:?}: raw {bad:?} in {line:?}");
        // the message itself parses back unchanged
        let got = match format {
            Format::Json => json::parse(body, Limits::default())
                .unwrap()
                .get("msg")
                .cloned()
                .unwrap(),
            Format::Text => {
                let quoted = &body[body.find("msg=").unwrap() + 4..];
                json::parse(quoted, Limits::default()).unwrap()
            }
        };
        assert_eq!(got, Value::String(msg.clone()), "{format:?}: {body:?}");
    }
}

#[test]
fn a_document_value_with_separators_round_trips_through_to_json() {
    let s = "x\u{85}\u{2028}\u{2029}\u{7f}\u{9b}[31my";
    let v = Value::String(s.into());
    let text = v.to_json();
    assert!(!text.chars().any(must_escape), "{text:?}");
    assert_eq!(json::parse(&text, Limits::default()).unwrap(), v);
}

// ---- the binary with a dead stderr ----

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let p = std::env::temp_dir().join(format!(
            "qa_log_audit_{tag}_{}_{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A data dir whose last WAL frame is torn, so opening it logs a warning.
fn torn_wal_dir(root: &Path) -> String {
    let data = root.join("data");
    let s = data.to_str().unwrap().to_string();
    let db = Engine::open(&s).unwrap();
    db.put("k", "v").unwrap();
    drop(db);
    let wal = std::fs::read_dir(&data)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".log"))
        .max()
        .unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&wal)
        .unwrap()
        .write_all(&[7, 7, 7])
        .unwrap();
    s
}

/// Starts the server with stderr a pipe whose reader is already closed, so
/// every stderr write gets EPIPE.
fn spawn_with_dead_stderr(args: &[&str]) -> Child {
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(writer)
        .spawn()
        .unwrap()
}

/// Reads the "serving ... on ADDR" line, or reports how the server died.
fn serving_addr(child: &mut Child) -> String {
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    if line.is_empty() {
        let status = child.wait().unwrap();
        panic!("server exited before serving, status {status:?}");
    }
    // keep draining stdout so later prints don't block
    std::thread::spawn(move || io::copy(&mut out, &mut io::sink()));
    line.trim_end().rsplit(" on ").next().unwrap().to_string()
}

fn still_serves(child: &mut Child, addr: &str) {
    for i in 0..20 {
        let mut c = Client::connect(addr).unwrap();
        c.ping().unwrap();
        assert_eq!(c.get("k").unwrap().as_deref(), Some("v"));
        c.put(&format!("n{i}"), "x").unwrap();
    }
    assert!(child.try_wait().unwrap().is_none(), "server exited");
}

#[test]
fn recovery_warning_to_a_closed_stderr_does_not_kill_the_server() {
    let d = Dir::new("torn");
    let data = torn_wal_dir(&d.0);
    let mut child = spawn_with_dead_stderr(&["--dir", &data, "--listen", "127.0.0.1:0"]);
    let addr = serving_addr(&mut child);
    still_serves(&mut child, &addr);
    let _ = child.kill();
    let _ = child.wait();
}

// The server binary's own startup warnings (eprintln!) are outside the
// logger: an empty users file prints one to stderr.
#[test]
fn startup_warning_to_a_closed_stderr_does_not_kill_the_server() {
    let d = Dir::new("users");
    let users = d.0.join("users");
    let u = users.to_str().unwrap();
    // a valid users file with no users: add one, then remove it
    let mut add = Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
        .args(["--users-file", u, "--add-user", "a"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    add.stdin
        .take()
        .unwrap()
        .write_all(b"pw-long-enough-123\n")
        .unwrap();
    assert!(add.wait().unwrap().success());
    let rm = Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
        .args(["--users-file", u, "--remove-user", "a"])
        .output()
        .unwrap();
    assert!(rm.status.success(), "{rm:?}");
    let data = d.0.join("data");
    let mut child = spawn_with_dead_stderr(&[
        "--dir",
        data.to_str().unwrap(),
        "--listen",
        "127.0.0.1:0",
        "--users-file",
        users.to_str().unwrap(),
    ]);
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    // the warning comes after the serving line: give it time to be written
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut status = None;
    while status.is_none() && Instant::now() < deadline {
        status = child.try_wait().unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        line.contains("serving") && status.is_none(),
        "server died on its users-file warning with stderr closed: stdout {line:?}, status {status:?}"
    );
}
