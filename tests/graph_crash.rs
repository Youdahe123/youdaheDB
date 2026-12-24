#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! Kills a graph writer mid-write, over and over, and checks that no edge is
//! ever left with one of its two keys, or pointing at a missing node (#97).

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use youdaheDB::Engine;

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "youdahedb-graph-crash-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos() as u64
}

// runs the writer for `run_for`, SIGKILLs it, returns how many ops it acked
fn kill_mid_write(dir: &Path, seed: u64, run_for: Duration) -> usize {
    let mut child = Command::new(env!("CARGO_BIN_EXE_graph_crash_writer"))
        .arg(dir)
        .arg(seed.to_string())
        .arg("4")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let collector = std::thread::spawn(move || BufReader::new(stdout).lines().count());
    std::thread::sleep(run_for);
    if let Some(status) = child.try_wait().unwrap() {
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        panic!("writer exited by itself ({status}): {stderr}");
    }
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert!(
        // a killed process on Windows has an exit code like any other
        status.code().is_none() || cfg!(windows),
        "expected death by signal, got {status}"
    );
    collector.join().unwrap()
}

fn sstable_count(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "sst"))
        .count()
}

fn assert_sound(dir: &Path, when: &str) {
    let db = Engine::open(dir.to_str().unwrap()).unwrap();
    let problems = db.graph_check("g").unwrap();
    assert!(problems.is_empty(), "{when}: {problems:#?}");
    // and again once the recovered data has gone through flush and compaction
    db.flush().unwrap();
    db.compact().unwrap();
    let problems = db.graph_check("g").unwrap();
    assert!(
        problems.is_empty(),
        "{when}, after flush and compaction: {problems:#?}"
    );
}

#[test]
fn no_half_edge_survives_a_kill() {
    let dir = TestDir::new("loop");
    let mut acked = 0;
    let mut tables = 0;
    for round in 0..8u64 {
        let run_for = Duration::from_millis(300 + now_nanos() % 500);
        let seed = now_nanos() ^ round;
        eprintln!("round {round}: seed {seed}, killed after {run_for:?}");
        acked += kill_mid_write(&dir.0, seed, run_for);
        // tables the writer flushed itself, before the checker's own flush
        tables = tables.max(sstable_count(&dir.0));
        assert_sound(&dir.0, &format!("round {round} (seed {seed})"));
    }
    // a harness that never wrote, or never reached disk tables, proves nothing
    assert!(acked > 100, "only {acked} ops acked across all rounds");
    assert!(
        tables > 0,
        "the writer never flushed: the kills only hit the log"
    );
}
