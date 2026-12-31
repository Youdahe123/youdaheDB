//! Security tests for batch writes on the wire (#212) and the SQL and cancel
//! paths next to them (#135): lying counts, permissions, memory outside the
//! budget, slots. Loopback only.
#![cfg(unix)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use youdaheDB::client::{Client, Options};
use youdaheDB::docs::{Op, MAX_BATCH_OPS, STRIPES};
use youdaheDB::env::std_env;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::{self, kind, ErrorCode, Request, Response, HEADER_LEN, MAX_FRAME};
use youdaheDB::Engine;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ydb-sec-batch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Dir(path)
    }
    fn at(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn start(tweak: impl FnOnce(&mut ServerConfig)) -> (Server, Engine, Dir) {
    let dir = Dir::new();
    let engine = Engine::open(&dir.at("db")).unwrap();
    let mut cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    tweak(&mut cfg);
    let server = Server::start(engine.clone(), &std_env(), cfg).unwrap();
    (server, engine, dir)
}

fn frame(kind: u8, id: u32, body: &[u8]) -> Vec<u8> {
    let mut f = ((body.len() + HEADER_LEN) as u32).to_le_bytes().to_vec();
    f.push(kind);
    f.push(0);
    f.extend(id.to_le_bytes());
    f.extend(body);
    f
}

fn recv(s: &mut TcpStream) -> (u32, Response) {
    let f = wire::read_frame(s, u32::MAX).unwrap();
    (f.id, Response::decode(f.kind, &f.body).unwrap())
}

fn open(addr: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(100))).unwrap();
    let hello = Request::Hello {
        min_version: 4,
        max_version: 4,
        capabilities: 0,
        mechanism: "NONE".into(),
    };
    s.write_all(&hello.encode(0)).unwrap();
    assert!(matches!(recv(&mut s).1, Response::Welcome { .. }));
    s
}

fn code(r: Response) -> ErrorCode {
    match r {
        Response::Error { code, .. } => code,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn lp(s: &[u8]) -> Vec<u8> {
    [&(s.len() as u32).to_le_bytes()[..], s].concat()
}

/// Bodies whose counts and lengths lie. Each holds a good put first where it
/// can, so a server that applied operations as it decoded them would show it.
#[test]
fn lying_batches_are_refused_whole_and_the_stream_stays_in_step() {
    let (server, engine, _d) = start(|_| {});
    let mut s = open(server.local_addr());
    let good = [&[1u8][..], &lp(b"smuggled"), &lp(b"x")].concat();
    let body = |count: u32, rest: &[u8]| [&count.to_le_bytes()[..], rest].concat();
    let with = |tail: &[u8]| body(2, &[&good[..], tail].concat());
    let ping_inside = [&good[..], &frame(kind::PING, 77, &[])].concat();
    let mut bodies = vec![
        vec![],
        vec![1, 0, 0],
        body(u32::MAX, &good),
        body(u32::MAX / 5 + 1, &good),
        body(MAX_BATCH_OPS as u32 + 1, &vec![2; 5 * (MAX_BATCH_OPS + 1)]),
        body(0, &good),
        body(1, &ping_inside),
        body(1, &[&good[..], &[0]].concat()),
        with(&[]),
        with(&[0; 5]),
        with(&[5; 5]),
        with(&[255; 5]),
        with(&[2, 255, 255, 255, 255]),
        with(&[&[1u8][..], &lp(b"k"), &u32::MAX.to_le_bytes()].concat()),
        with(&[&[1u8][..], &lp(b"\xff\xfe"), &lp(b"v")].concat()),
        with(&[&[1u8][..], &lp(b"k"), &lp(b"\xc3")].concat()),
        with(&[&[2u8][..], &lp(b"\0d\0x\0y")].concat()),
        with(&[&[3u8][..], &lp(b"c\0x"), &lp(b"i"), &lp(b"{}")].concat()),
        with(&[&[3u8][..], &lp(b"c"), &lp(b"i\0"), &lp(b"{}")].concat()),
        with(&[&[3u8][..], &lp(b"c"), &lp(b"i"), &lp(b"[]")].concat()),
        with(&[&[4u8][..], &lp(b"c"), &lp(&[b'i'; 513])].concat()),
        with(&[&[4u8][..], &lp(b""), &lp(b"i")].concat()),
    ];
    // every truncation of a good body too
    let whole = with(&[&[3u8][..], &lp(b"c"), &lp(b"i"), &lp(b"{\"a\":1}")].concat());
    bodies.extend((0..whole.len()).map(|n| whole[..n].to_vec()));
    let n = bodies.len();
    for (i, b) in bodies.into_iter().enumerate() {
        let id = 100 + i as u32;
        s.write_all(&frame(kind::WRITE_BATCH, id, &b)).unwrap();
        s.write_all(&frame(kind::PING, 9, &[])).unwrap();
        let (got, r) = recv(&mut s);
        assert_eq!(got, id);
        code(r);
        assert_eq!(recv(&mut s), (9, Response::Pong), "body {i}");
        assert_eq!(engine.get("smuggled").unwrap(), None, "body {i} applied");
        assert!(engine.doc_get("c", "i").unwrap().is_none(), "body {i}");
    }
    println!("{n} bodies refused");
    // one byte over the frame limit: told so, closed, never buffered
    let mut s = open(server.local_addr());
    s.write_all(&(MAX_FRAME + 1).to_le_bytes()).unwrap();
    assert_eq!(code(recv(&mut s).1), ErrorCode::TOO_LARGE);
}

#[test]
fn a_read_only_user_cannot_batch_and_nobody_can_before_login() {
    let env = std_env();
    let mut users = UsersFile::new(&env, 4096).unwrap();
    for name in ["ro", "rw"] {
        users.set_password(&env, name, "password-1").unwrap();
    }
    users.set_readonly("ro", true);
    let (server, engine, _d) = start(|c| c.users = Some(Arc::new(users)));
    let addr = server.local_addr();
    let mut rw = Client::connect_with(addr, Options::new().login("rw", "password-1")).unwrap();
    rw.put("keep", "1").unwrap();
    let mut ro = Client::connect_with(addr, Options::new().login("ro", "password-1")).unwrap();
    let mut batches = vec![youdaheDB::client::Batch::new(); 4];
    batches[0].put("keep", "2");
    batches[1].delete("keep");
    batches[2].upsert("c", "i", "{}");
    batches[3].delete_doc("c", "i");
    for b in &batches {
        let e = ro.write(b).unwrap_err().to_string();
        assert!(e.contains("read-only"), "{e}");
    }
    assert_eq!(engine.get("keep").unwrap().as_deref(), Some("1"));
    assert!(engine.doc_get("c", "i").unwrap().is_none());

    // before login: a small batch is refused, a big one isn't even read
    let batch = Request::WriteBatch {
        ops: vec![Op::Delete { key: "keep".into() }],
    };
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(&batch.encode(1)).unwrap();
    assert_eq!(code(recv(&mut s).1), ErrorCode::HANDSHAKE_REQUIRED);
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(&MAX_FRAME.to_le_bytes()).unwrap();
    assert_eq!(code(recv(&mut s).1), ErrorCode::TOO_LARGE);
    assert_eq!(engine.get("keep").unwrap().as_deref(), Some("1"));
}

/// Clients that leave with a SELECT, a batch or half a batch in flight, by
/// close or half-close: every connection and budget byte comes back.
#[test]
fn leaving_mid_request_leaks_no_slot_and_no_budget() {
    const BUDGET: usize = 32 << 20;
    let (server, engine, _d) = start(|c| {
        c.max_connections = 8;
        c.memory_budget = BUDGET;
    });
    engine.sql("CREATE TABLE t (id TEXT, v TEXT)", &[]).unwrap();
    let addr = server.local_addr();
    let ops: Vec<Op> = (0..500)
        .map(|i| Op::Upsert {
            coll: "t".into(),
            id: format!("{i:04}"),
            doc: format!(r#"{{"v":"{}"}}"#, "x".repeat(1000)),
        })
        .collect();
    engine.write_ops(&ops).unwrap();
    let batch = Request::WriteBatch { ops }.encode(1);
    let select = Request::Sql {
        statement: "SELECT * FROM t WHERE v = 'no' ORDER BY v".into(),
        params: "[]".into(),
    }
    .encode(2);
    for round in 0..200 {
        // a slot may take a moment to come back, but it must
        wait_until("a free slot", || server.connections() < 8);
        let mut s = open(addr);
        match round % 5 {
            0 => s.write_all(&select).unwrap(),
            1 => s
                .write_all(&[&select[..], &select, &batch].concat())
                .unwrap(),
            2 => s.write_all(&batch[..batch.len() / 2]).unwrap(),
            3 => s.write_all(&batch).unwrap(),
            _ => s.write_all(&[&batch[..], &select[..9]].concat()).unwrap(),
        }
        if round % 2 == 0 {
            s.shutdown(Shutdown::Write).unwrap();
            let _ = s.read_to_end(&mut Vec::new());
        }
    }
    wait_until("every slot back", || server.connections() == 0);
    // the whole budget is back: SQL and SCAN reserve about 8.3 MiB each, and
    // the largest batch over 8 MiB
    let mut all: Vec<_> = (0..3).map(|_| open(addr)).collect();
    for s in &mut all {
        s.write_all(&select).unwrap();
        s.write_all(&batch).unwrap();
    }
    for s in &mut all {
        assert!(matches!(recv(s).1, Response::Value(Some(_))));
        assert_eq!(recv(s).1, Response::Ok);
    }
}

struct Spawned {
    child: Child,
    addr: SocketAddr,
    _dir: Dir,
}

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(budget: &str) -> Spawned {
    let dir = Dir::new();
    let mut child = Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
        .args(["--dir", &dir.at("db"), "--listen", "127.0.0.1:0"])
        .args(["--memory-budget", budget])
        // glibc keeps freed memory for each thread, which would count as in use
        .env("MALLOC_ARENA_MAX", "1")
        .env("MALLOC_TRIM_THRESHOLD_", "131072")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line.trim().rsplit(' ').next().unwrap().parse().unwrap();
    Spawned {
        child,
        addr,
        _dir: dir,
    }
}

fn rss_mib(pid: u32) -> u64 {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim().parse::<u64>().unwrap_or(0) / 1024
}

// as docs::Locks::stripe_index
fn stripe(coll: &str, id: &str) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in coll.bytes().chain([0]).chain(id.bytes()) {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    (h % STRIPES as u64) as usize
}

/// Five documents of 2,000 indexed numbers, all on one stripe: a request of
/// about 50 KB that becomes over 5 MB of index entries.
fn wide_batch(on: usize) -> Vec<u8> {
    let tail = "i".repeat(490);
    let numbers: Vec<String> = (0..2000).map(|n| n.to_string()).collect();
    let doc = format!(r#"{{"t":[{}]}}"#, numbers.join(","));
    let ops = (0u64..)
        .map(|n| format!("{n:08}{tail}"))
        .filter(|id| stripe("c", id) == on)
        .take(5)
        .map(|id| Op::Upsert {
            coll: "c".into(),
            id,
            doc: doc.clone(),
        })
        .collect();
    Request::WriteBatch { ops }.encode(1)
}

/// One document whose array is far over the limit on index entries. It is
/// refused, but only after its entries are made: over 50 MB of them.
fn refused_batch(on: usize) -> Vec<u8> {
    let tail = "i".repeat(490);
    let numbers: Vec<String> = (0..90_000).map(|n| n.to_string()).collect();
    let id = (0u64..)
        .map(|n| format!("{n:08}{tail}"))
        .find(|id| stripe("c", id) == on)
        .unwrap();
    let ops = vec![Op::Upsert {
        coll: "c".into(),
        id,
        doc: format!(r#"{{"t":[{}]}}"#, numbers.join(",")),
    }];
    Request::WriteBatch { ops }.encode(1)
}

/// Sends `frames` from `clients` connections at once and returns the most
/// memory the server held. Every answer must pass `fine`.
fn peak_with(
    clients: usize,
    frames: &[Vec<u8>],
    fine: fn(&Response) -> bool,
) -> (u64, usize, Duration) {
    let srv = spawn("16MiB");
    let addr = srv.addr;
    Client::connect(addr)
        .unwrap()
        .create_index("c", "t")
        .unwrap();
    let bytes = frames.iter().map(Vec::len).sum();
    let gate = Barrier::new(clients);
    let done = AtomicBool::new(false);
    let started = Instant::now();
    let peak = std::thread::scope(|s| {
        let pid = srv.child.id();
        let done = &done;
        let sampler = s.spawn(move || {
            let mut peak = 0;
            while !done.load(Ordering::SeqCst) {
                peak = peak.max(rss_mib(pid));
                std::thread::sleep(Duration::from_millis(5));
            }
            peak
        });
        let gate = &gate;
        let senders: Vec<_> = (0..clients)
            .map(|c| {
                s.spawn(move || {
                    let mut conn = open(addr);
                    gate.wait();
                    for f in frames.iter().skip(c).step_by(clients) {
                        conn.write_all(f).unwrap();
                        let answer = recv(&mut conn).1;
                        assert!(fine(&answer), "{answer:?}");
                    }
                })
            })
            .collect();
        let ended: Vec<_> = senders.into_iter().map(|t| t.join()).collect();
        done.store(true, Ordering::SeqCst);
        let peak = sampler.join().unwrap();
        assert!(ended.iter().all(|e| e.is_ok()));
        peak
    });
    (peak, bytes, started.elapsed())
}

// The memory budget counts requests, not the index entries they turn into, so
// batches with many of those take turns. Eight batches one at a time, then 16
// at once. More would take minutes in a debug build on a busy machine.
#[test]
fn index_entries_of_many_batches_at_once_do_not_pile_up() {
    let wide = |n| (0..n).map(wide_batch).collect::<Vec<_>>();
    let (one, _, t1) = peak_with(1, &wide(8), |r| *r == Response::Ok);
    let (many, bytes, t16) = peak_with(16, &wide(16), |r| *r == Response::Ok);
    println!(
        "{} KiB sent by 16; budget 16 MiB; peak RSS {one} MiB from 1 client ({t1:?}), \
         {many} MiB from 16 ({t16:?})",
        bytes / 1024
    );
    assert!(
        many < 2 * one,
        "peak {many} MiB, {one} MiB when sent one at a time, budget 16 MiB"
    );
}

#[test]
fn batches_refused_for_their_index_entries_do_not_pile_up() {
    let frames: Vec<_> = (0..8).map(refused_batch).collect();
    let refused = |r: &Response| matches!(r, Response::Error { .. });
    let (one, _, t1) = peak_with(1, &frames, refused);
    let (many, bytes, t8) = peak_with(8, &frames, refused);
    println!(
        "{} KiB sent by 8; peak RSS {one} MiB from 1 client ({t1:?}), {many} MiB from 8 ({t8:?})",
        bytes / 1024
    );
    assert!(many < 2 * one, "peak {many} MiB, {one} MiB one at a time");
}

/// Statements at the 64 KiB limit, built to make the parser or the position
/// counting slow, or to put a token start next to a wide character.
#[test]
fn longest_hostile_statements_answer_fast_and_keep_the_connection() {
    let (server, engine, _d) = start(|_| {});
    engine.sql("CREATE TABLE t (id TEXT, v TEXT)", &[]).unwrap();
    let mut s = open(server.local_addr());
    let fill = |head: &str, unit: &str, tail: &str| {
        let n = (65536 - head.len() - tail.len()) / unit.len();
        format!("{head}{}{tail}", unit.repeat(n))
    };
    let from = "SELECT * FROM t WHERE v = ";
    let statements = [
        fill("", "\n", "x"),
        fill("", "\u{2028}", "\u{1f600}"),
        fill("SELECT", "\u{3000}", "\u{1f600}"),
        fill(from, "''", ""),
        fill(from, "'", ""),
        fill(from, "\u{1f600}", "'"),
        fill(&format!("{from}'"), "\u{1f600}''", ""),
        fill(&format!("{from}'"), "\u{1f600}\n", "' \u{e9}"),
        fill(from, "9", ""),
        fill(from, "1e", ""),
        fill(from, "-", ""),
        fill("SELECT ", "a,", "a FROM t"),
        fill("INSERT INTO t (id) VALUES ('", "\u{e9}", "')"),
        fill("SELECT * FROM t ORDER BY ", "v ", ""),
        fill("", "x", ""),
        "\0".repeat(65536),
    ];
    let mut slowest = Duration::ZERO;
    for (i, statement) in statements.into_iter().enumerate() {
        let started = Instant::now();
        let req = Request::Sql {
            statement,
            params: "[]".into(),
        };
        s.write_all(&req.encode(i as u32)).unwrap();
        let (id, _) = recv(&mut s);
        assert_eq!(id, i as u32);
        slowest = slowest.max(started.elapsed());
        s.write_all(&frame(kind::PING, 9, &[])).unwrap();
        assert_eq!(recv(&mut s), (9, Response::Pong), "statement {i}");
    }
    println!("slowest {slowest:?}");
    assert!(slowest < Duration::from_secs(5), "{slowest:?}");
}
