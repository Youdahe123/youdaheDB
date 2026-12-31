//! QA for #135 on real files and sockets: a cancelled SELECT stops the work
//! and lets writers on, and a client that leaves during a write leaves all
//! of it or none of it.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::Write;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use youdaheDB::client::Client;
use youdaheDB::docs::Op;
use youdaheDB::env::std_env;
use youdaheDB::json::{self, Value};
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{self, Request, Response, MAX_RESPONSE_FRAME};
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);
const PATIENCE: Duration = Duration::from_secs(30);

struct Running {
    server: Server,
    engine: Engine,
    dir: PathBuf,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.server.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start() -> Running {
    let dir = std::env::temp_dir().join(format!(
        "ydb-qa-cancel-disk-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = Engine::open(dir.to_str().unwrap()).unwrap();
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    Running {
        server: Server::start(engine.clone(), &std_env(), cfg).unwrap(),
        engine,
        dir,
    }
}

fn wait_for(what: &str, done: impl Fn() -> bool) -> Duration {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "waited too long for {what}");
        thread::sleep(Duration::from_micros(200));
    }
    start.elapsed()
}

fn j(s: &str) -> Value {
    json::parse(s, json::Limits::default()).unwrap()
}

fn sql(statement: &str) -> Request {
    Request::Sql {
        statement: statement.into(),
        params: "[]".into(),
    }
}

/// A raw version 4 connection, past its handshake.
fn open(addr: SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    let hello = Request::Hello {
        min_version: 4,
        max_version: 4,
        capabilities: 0,
        mechanism: "NONE".into(),
    };
    s.write_all(&hello.encode(0)).unwrap();
    let f = wire::read_frame(&mut s, MAX_RESPONSE_FRAME).unwrap();
    let r = Response::decode(f.kind, &f.body).unwrap();
    assert!(matches!(r, Response::Welcome { version: 4, .. }), "{r:?}");
    s
}

fn fill(e: &Engine, coll: &str, rows: usize) {
    let doc = format!(r#"{{"n":1,"pad":"{}"}}"#, "x".repeat(200));
    for chunk in (0..rows).collect::<Vec<_>>().chunks(1000) {
        let ops = chunk.iter().map(|i| Op::Upsert {
            coll: coll.into(),
            id: format!("{i:07}"),
            doc: doc.clone(),
        });
        e.write_ops(&ops.collect::<Vec<_>>()).unwrap();
    }
}

#[test]
fn a_cancelled_big_select_stops_and_writers_keep_going() {
    const ROWS: usize = 100_000;
    let r = start();
    fill(&r.engine, "big", ROWS);
    let addr = r.server.local_addr();
    const SLOW: &str = "SELECT id FROM big WHERE n = -1";

    let mut c = Client::connect(addr).unwrap();
    let t = Instant::now();
    assert!(c.sql(SLOW, "[]").unwrap().contains(r#""scanned":100000"#));
    let full = t.elapsed();
    drop(c);
    wait_for("idle", || r.server.connections() == 0);

    // 16 scans at once, all cancelled while a writer works through them
    let mut clients: Vec<TcpStream> = (0..16).map(|_| open(addr)).collect();
    for c in &mut clients {
        c.write_all(&sql(SLOW).encode(1)).unwrap();
    }
    let mut writer = Client::connect(addr).unwrap();
    let mut slowest = Duration::ZERO;
    for i in 0..20 {
        let t = Instant::now();
        writer.insert("w", &i.to_string(), "{}").unwrap();
        slowest = slowest.max(t.elapsed());
    }
    assert!(r.server.connections() > 1, "scans ended before the cancel");
    drop(clients);
    let freed = wait_for("the scans' slots", || r.server.connections() == 1);
    let t = Instant::now();
    writer.insert("w", "after", "{}").unwrap();
    println!(
        "full scan {full:?}; 16 cancelled scans gone in {freed:?}; slowest \
         write beside them {slowest:?}, after {:?}",
        t.elapsed()
    );
    assert!(freed < full / 2, "{freed:?} against {full:?}");
}

/// Deleted rows fill no page, so a scan crosses all of them between two
/// looks at the connection.
#[test]
#[ignore = "known gap: a page has no limit on the deleted rows it crosses"]
fn a_select_over_deleted_rows_can_be_cancelled_too() {
    const ROWS: usize = 200_000;
    let r = start();
    fill(&r.engine, "gone", ROWS);
    for chunk in (0..ROWS).collect::<Vec<_>>().chunks(1000) {
        let ops = chunk.iter().map(|i| Op::DeleteDoc {
            coll: "gone".into(),
            id: format!("{i:07}"),
        });
        r.engine.write_ops(&ops.collect::<Vec<_>>()).unwrap();
    }
    let addr = r.server.local_addr();
    let mut c = Client::connect(addr).unwrap();
    let t = Instant::now();
    assert!(c
        .sql("SELECT id FROM gone", "[]")
        .unwrap()
        .contains(r#""scanned":0"#));
    let full = t.elapsed();
    drop(c);
    wait_for("idle", || r.server.connections() == 0);
    let mut c = open(addr);
    c.write_all(&sql("SELECT id FROM gone").encode(1)).unwrap();
    thread::sleep(full / 10);
    drop(c);
    // a document write waits for the same page
    let t = Instant::now();
    r.engine.doc_upsert("w", "1", &j("{}")).unwrap();
    let write = t.elapsed();
    let freed = write + wait_for("the slot", || r.server.connections() == 0);
    println!(
        "scan over {ROWS} deleted rows {full:?}; gone {freed:?} after a \
         cancel; a write meanwhile took {write:?}"
    );
    assert!(freed < full / 2, "{freed:?} against {full:?}");
}

/// Every kind of write, cut at every byte and closed there: short of its
/// last byte it changes nothing; whole, it is all there.
#[test]
fn a_write_whose_client_leaves_is_all_there_or_not_at_all() {
    let r = start();
    let addr = r.server.local_addr();
    let e = &r.engine;
    e.create_index("t", "a").unwrap();
    let old = j(r#"{"a":1,"b":1}"#);
    let new = j(r#"{"a":2,"b":2}"#);
    let batch = (0..40).map(|i| Op::Upsert {
        coll: "t".into(),
        id: format!("b{i:02}"),
        doc: r#"{"a":2,"b":2}"#.into(),
    });
    let doc = || r#"{"a":2,"b":2}"#.to_string();
    let (coll, id) = (|| "t".to_string(), || "x".to_string());
    // (request, whether `x` is there first, `x` afterwards)
    let writes = [
        (
            sql("INSERT INTO t (id, a, b) VALUES ('x', 2, 2)"),
            false,
            Some(&new),
        ),
        (
            sql("UPDATE t SET a = 2, b = 2 WHERE id = 'x'"),
            true,
            Some(&new),
        ),
        (sql("DELETE FROM t WHERE id = 'x'"), true, None),
        (
            Request::DocInsert {
                coll: coll(),
                id: id(),
                doc: doc(),
            },
            false,
            Some(&new),
        ),
        (
            Request::DocReplace {
                coll: coll(),
                id: id(),
                doc: doc(),
            },
            true,
            Some(&new),
        ),
        (
            Request::DocPatch {
                coll: coll(),
                id: id(),
                patch: doc(),
            },
            true,
            Some(&new),
        ),
        (
            Request::DocDelete {
                coll: coll(),
                id: id(),
            },
            true,
            None,
        ),
    ];
    let send = |bytes: &[u8], half: bool| {
        let mut c = open(addr);
        c.write_all(bytes).unwrap();
        if half {
            c.shutdown(Shutdown::Write).unwrap();
        }
        drop(c);
        wait_for("the slot", || r.server.connections() == 0);
    };
    for (req, there, after) in &writes {
        let frame = req.encode(1);
        for cut in 0..=frame.len() {
            let _ = e.doc_delete("t", "x");
            if *there {
                e.doc_upsert("t", "x", &old).unwrap();
            }
            send(&frame[..cut], cut % 2 == 0);
            let want = match cut == frame.len() {
                true => *after,
                false => there.then_some(&old),
            };
            let got = e.doc_get("t", "x").unwrap();
            assert_eq!(got.as_ref(), want, "{req:?} cut at {cut}");
        }
    }
    let _ = e.doc_delete("t", "x");
    let frame = Request::WriteBatch {
        ops: batch.collect(),
    }
    .encode(1);
    for cut in (0..frame.len()).step_by(37).chain([frame.len() - 1]) {
        send(&frame[..cut], cut % 2 == 0);
        assert_eq!(e.doc_scan("t", None, 100).unwrap(), [], "cut at {cut}");
    }
    send(&frame, false);
    assert_eq!(e.doc_scan("t", None, 100).unwrap().len(), 40);
}

/// Batches whose clients leave at once, under readers: no page ever shows
/// part of one.
#[test]
fn an_abandoned_batch_is_never_seen_in_part() {
    const EACH: usize = 100;
    let r = start();
    let addr = r.server.local_addr();
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    let rows = r.engine.doc_scan("b", None, EACH + 1).unwrap();
                    let same = rows.iter().all(|(_, d)| d == &rows[0].1);
                    assert!(rows.is_empty() || rows.len() == EACH && same, "{rows:?}");
                }
            });
        }
        let writers: Vec<_> = (0..4)
            .map(|w| {
                s.spawn(move || {
                    for i in 0..50 {
                        let ops = (0..EACH).map(|k| Op::Upsert {
                            coll: "b".into(),
                            id: format!("{k:03}"),
                            doc: format!(r#"{{"w":{w},"i":{i}}}"#),
                        });
                        let ops = ops.collect();
                        let mut c = open(addr);
                        c.write_all(&Request::WriteBatch { ops }.encode(1)).unwrap();
                    }
                })
            })
            .collect();
        let ended: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
        thread::sleep(Duration::from_millis(100));
        done.store(true, Ordering::SeqCst);
        assert!(ended.iter().all(|w| w.is_ok()));
    });
    wait_for("the slots", || r.server.connections() == 0);
    assert_eq!(r.engine.doc_scan("b", None, 1000).unwrap().len(), EACH);
}
