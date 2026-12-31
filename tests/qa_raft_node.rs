//! #24 and #25 outside the simulator: three nodes on the real clock, the real disk
//! and real randomness, each on its own thread, using only the public API.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use youdaheDB::env::std_env;
use youdaheDB::raft::{Config, Entry, Index, Message, Node, NodeId, RaftStorage, Role, Term};

/// What each node last was, and who led each term.
#[derive(Default)]
struct Seen {
    roles: BTreeMap<NodeId, (Term, Role)>,
    leaders: BTreeMap<Term, NodeId>,
    // where each running node's log ends
    ends: BTreeMap<NodeId, (Index, Term)>,
    // how many more entries the leader should add
    wanted: u64,
}

type Peers = Arc<Mutex<BTreeMap<NodeId, Sender<Message>>>>;

struct Cluster {
    dir: PathBuf,
    peers: Peers,
    seen: Arc<Mutex<Seen>>,
    threads: BTreeMap<NodeId, JoinHandle<()>>,
}

/// The loop a driver is asked to run: every waiting message, then `tick`.
/// Ends when its sender is taken out of `peers`.
fn drive(mut node: Node, rx: Receiver<Message>, peers: Peers, seen: Arc<Mutex<Seen>>) {
    loop {
        let mut out = Vec::new();
        let mut next = rx.recv_timeout(Duration::from_millis(2));
        loop {
            match next {
                Ok(m) => out.extend(node.step(m).unwrap().messages),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
            next = rx.try_recv().map_err(|_| RecvTimeoutError::Timeout);
        }
        out.extend(node.tick().unwrap().messages);
        if *node.role() == Role::Leader {
            let n = std::mem::take(&mut seen.lock().unwrap().wanted);
            let data = (0..n).map(|i| format!("{}-{i}", node.term()).into_bytes());
            out.extend(node.propose(data.collect()).unwrap().1.messages);
        }
        {
            let mut seen = seen.lock().unwrap();
            let now = (node.term(), node.role().clone());
            if now.1 == Role::Leader {
                let first = *seen.leaders.entry(now.0).or_insert(node.id());
                assert_eq!(first, node.id(), "two leaders in term {}", now.0);
            }
            seen.roles.insert(node.id(), now);
            let log = node.storage();
            let end = (log.last_index(), log.last_term());
            seen.ends.insert(node.id(), end);
        }
        let peers = peers.lock().unwrap();
        for m in out {
            if let Some(tx) = peers.get(&m.to) {
                let _ = tx.send(m);
            }
        }
    }
}

impl Cluster {
    fn new(n: u64) -> Cluster {
        let dir = std::env::temp_dir().join(format!("ydb-qa-raft-node-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut c = Cluster {
            dir,
            peers: Peers::default(),
            seen: Arc::default(),
            threads: BTreeMap::new(),
        };
        for id in 1..=n {
            c.start(id, n);
        }
        c
    }

    fn path(&self, id: NodeId) -> PathBuf {
        Path::new(&self.dir).join(id.to_string())
    }

    fn start(&mut self, id: NodeId, n: u64) {
        let env = std_env();
        let storage = RaftStorage::open(&env, &self.path(id), id).unwrap();
        let node = Node::new(Config::new(id, 1..=n), storage, env).unwrap();
        let (tx, rx) = channel();
        self.peers.lock().unwrap().insert(id, tx);
        let (peers, seen) = (self.peers.clone(), self.seen.clone());
        let t = std::thread::spawn(move || drive(node, rx, peers, seen));
        self.threads.insert(id, t);
    }

    fn stop(&mut self, id: NodeId) {
        self.peers.lock().unwrap().remove(&id);
        self.threads.remove(&id).unwrap().join().unwrap();
        let mut seen = self.seen.lock().unwrap();
        seen.roles.remove(&id);
        seen.ends.remove(&id);
    }

    /// Adds `n` entries and waits until every running node has them.
    fn write(&self, n: u64) {
        let (leader, _) = self.elect();
        let before = {
            let mut seen = self.seen.lock().unwrap();
            seen.wanted = n;
            seen.ends[&leader].0
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            {
                let seen = self.seen.lock().unwrap();
                let first = *seen.ends.values().next().unwrap();
                if first.0 >= before + n && seen.ends.values().all(|&e| e == first) {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("logs differ: {:?}", self.seen.lock().unwrap().ends);
    }

    fn log(&self, id: NodeId) -> Vec<Entry> {
        let s = RaftStorage::open(&std_env(), &self.path(id), id).unwrap();
        s.entries(1, s.last_index() + 1, usize::MAX).unwrap()
    }

    /// Waits until every running node follows one leader in one term. The
    /// limit is far above the usual 300ms, for a busy machine's fsyncs.
    fn elect(&self) -> (NodeId, Term) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            {
                let seen = self.seen.lock().unwrap();
                let mut roles = seen.roles.iter();
                if let Some((&id, (term, _))) = roles.find(|(_, r)| r.1 == Role::Leader) {
                    let follows = Role::Follower { leader: Some(id) };
                    let all = seen.roles.len() == self.threads.len();
                    let mut roles = seen.roles.iter();
                    if all && roles.all(|(&i, (t, r))| t == term && (i == id || *r == follows)) {
                        println!("leader {id} of term {term} after {:?}", start.elapsed());
                        return (id, *term);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("no leader: {:?}", self.seen.lock().unwrap().roles);
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        // the threads end when their senders are gone
        if let Ok(mut p) = self.peers.lock() {
            p.clear();
        }
        for (_, t) in std::mem::take(&mut self.threads) {
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn qa_real_clocks_and_disks_replace_a_leader_and_keep_one_log() {
    let mut c = Cluster::new(3);
    for _ in 0..5 {
        c.write(100);
        let (old, term) = c.elect();
        c.stop(old);
        // the one that is down has to catch up on these
        c.write(100);
        let (new, later) = c.elect();
        assert_ne!(new, old);
        assert!(later > term, "term {later} after {term}");
        c.start(old, 3);
        let (_, last) = c.elect();
        assert!(last >= later);
    }
    c.write(1);
    for id in 1..=3 {
        c.stop(id);
    }
    let log = c.log(1);
    assert!(log.len() >= 1001, "{}", log.len());
    assert_eq!(c.log(2), log);
    assert_eq!(c.log(3), log);
}
