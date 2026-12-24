//! #23: Raft's term, vote and log survive a real SIGKILL. The page cache
//! survives a process kill, so this checks the process side (nothing
//! acknowledged before it is written); the MemEnv crash tests in
//! src/raft/storage/tests.rs cover power loss.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use youdaheDB::env::std_env;
use youdaheDB::raft::RaftStorage;

fn data_for(index: u64) -> Vec<u8> {
    let seed = format!("entry-{index}-");
    seed.repeat(200 / seed.len() + 1).into_bytes()[..200].to_vec()
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("ydb-raft-crash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        TestDir(p)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// runs the writer for `run_for`, SIGKILLs it, returns the lines it acked
fn kill_after(dir: &Path, run_for: Duration) -> Vec<String> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_raft_crash_writer"))
        .arg(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let acked = Arc::new(Mutex::new(Vec::new()));
    let stdout = child.stdout.take().unwrap();
    let collector = {
        let acked = acked.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                acked.lock().unwrap().push(line.unwrap());
            }
        })
    };
    std::thread::sleep(run_for);
    if let Some(status) = child.try_wait().unwrap() {
        panic!("writer exited by itself: {status}");
    }
    child.kill().unwrap();
    assert!(
        // a killed process on Windows has an exit code like any other
        child.wait().unwrap().code().is_none() || cfg!(windows),
        "expected death by signal"
    );
    collector.join().unwrap();
    Arc::try_unwrap(acked).unwrap().into_inner().unwrap()
}

#[test]
fn term_vote_and_log_survive_sigkill() {
    let d = TestDir::new();
    // seeded delays, so a failure replays the same schedule
    let mut seed = 0x5EED_u64;
    let mut total = 0;
    for round in 0..5 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let ms = 60 + (seed >> 33) % 300;
        let acked = kill_after(&d.0, Duration::from_millis(ms));
        total += acked.len();
        let s = RaftStorage::open(&std_env(), &d.0, 1)
            .unwrap_or_else(|e| panic!("round {round}: reopen failed: {e}"));
        let hs = s.hard_state();
        if let Some(h) = acked.iter().rev().find(|l| l.starts_with("H ")) {
            let v: Vec<u64> = h[2..].split(' ').map(|x| x.parse().unwrap()).collect();
            assert!(
                hs.term >= v[0],
                "round {round}: term {} < acked {}",
                hs.term,
                v[0]
            );
            if hs.term == v[0] {
                assert_eq!(hs.voted_for, Some(v[1]), "round {round}: lost the vote");
            }
        }
        if let Some(a) = acked.iter().rev().find(|l| l.starts_with("A ")) {
            let v: Vec<u64> = a[2..].split(' ').map(|x| x.parse().unwrap()).collect();
            assert!(s.last_index() >= v[0], "round {round}: lost acked entries");
            let es = s.entries(1, v[0] + 1, usize::MAX).unwrap();
            for e in &es {
                assert_eq!(
                    e.data,
                    data_for(e.index),
                    "round {round}: entry {}",
                    e.index
                );
            }
            assert_eq!(es.last().unwrap().term, v[1], "round {round}");
        }
    }
    assert!(
        total > 20,
        "the writer barely ran ({total} acks): the test proves nothing"
    );
}
