//! Batch writes (#212) over the wire: version 4 negotiation, the errors a
//! client sees, and the Rust client, including a lost answer.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use youdaheDB::client::{Batch, Client, Error, Options, Pool};
use youdaheDB::docs::{Op, MAX_BATCH_OPS};
use youdaheDB::env::std_env;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{self, ErrorCode, Request, Response, MAX_FRAME, MAX_RESPONSE_FRAME};
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Running {
    server: Server,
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
        "ydb-batch-wire-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let engine = Engine::open(dir.join("db").to_str().unwrap()).unwrap();
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    Running {
        server: Server::start(engine, &std_env(), cfg).unwrap(),
        dir,
    }
}

fn raw(addr: SocketAddr, version: u16) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let hello = Request::Hello {
        min_version: 1,
        max_version: version,
        capabilities: 0,
        mechanism: "NONE".into(),
    };
    let r = call(&mut s, 1, &hello);
    assert!(matches!(r, Response::Welcome { version: v, .. } if v == version));
    s
}

fn call(s: &mut TcpStream, id: u32, req: &Request) -> Response {
    s.write_all(&req.encode(id)).unwrap();
    let f = wire::read_frame(s, MAX_RESPONSE_FRAME).unwrap();
    assert_eq!(f.id, id);
    Response::decode(f.kind, &f.body).unwrap()
}

fn refused(r: Response) -> (ErrorCode, String) {
    match r {
        Response::Error { code, message } => (code, message),
        other => panic!("expected an error, got {other:?}"),
    }
}

fn put(key: &str, value: &str) -> Op {
    Op::Put {
        key: key.into(),
        value: value.into(),
    }
}

fn upsert(id: &str, doc: &str) -> Op {
    Op::Upsert {
        coll: "people".into(),
        id: id.into(),
        doc: doc.into(),
    }
}

#[test]
fn an_older_session_refuses_a_batch_and_keeps_going() {
    let srv = start();
    let mut s = raw(srv.server.local_addr(), 3);
    let batch = Request::WriteBatch {
        ops: vec![put("k", "v")],
    };
    let (code, message) = refused(call(&mut s, 2, &batch));
    assert_eq!(code, ErrorCode::BAD_REQUEST);
    assert!(message.contains("version 4"), "{message}");
    let get = Request::Get { key: "k".into() };
    assert_eq!(call(&mut s, 3, &get), Response::Value(None));
}

#[test]
fn a_refused_batch_names_its_operation_writes_nothing_and_stays_connected() {
    let srv = start();
    let mut s = raw(srv.server.local_addr(), 4);
    for (bad, want, named) in [
        (
            upsert("ada", "{"),
            ErrorCode::INVALID_DOCUMENT,
            "batch op 1 (people/ada): ",
        ),
        (put("\0c\0x", "{}"), ErrorCode::BAD_REQUEST, "batch op 1: "),
        (
            put(&"k".repeat(70_000), ""),
            ErrorCode::TOO_LARGE,
            "batch op 1: ",
        ),
    ] {
        let ops = vec![put("k", "v"), bad];
        let (code, message) = refused(call(&mut s, 2, &Request::WriteBatch { ops }));
        assert_eq!(code, want, "{message}");
        assert!(message.starts_with(named), "{message}");
    }
    let ops = vec![Op::Delete { key: "k".into() }; MAX_BATCH_OPS + 1];
    let (code, _) = refused(call(&mut s, 2, &Request::WriteBatch { ops }));
    assert_eq!(code, ErrorCode::TOO_LARGE);
    let get = Request::Get { key: "k".into() };
    assert_eq!(call(&mut s, 3, &get), Response::Value(None));
}

#[test]
fn the_client_and_pool_write_batches() {
    let srv = start();
    let addr = srv.server.local_addr();
    let mut c = Client::connect(addr).unwrap();
    assert_eq!(c.protocol_version(), 4);
    c.put("old", "1").unwrap();
    c.upsert("people", "bob", "{}").unwrap();
    let mut b = Batch::new();
    b.put("k", "v")
        .delete("old")
        .upsert("people", "ada", r#"{ "age": 36 }"#)
        .delete_doc("people", "bob")
        .delete_doc("people", "nobody");
    assert_eq!(b.len(), 5);
    c.write(&b).unwrap();
    assert_eq!(c.get("k").unwrap().as_deref(), Some("v"));
    assert_eq!(c.get("old").unwrap(), None);
    let ada = c.get_doc("people", "ada").unwrap();
    assert_eq!(ada.as_deref(), Some(r#"{"age":36}"#));
    assert_eq!(c.get_doc("people", "bob").unwrap(), None);

    let pool = Pool::new(addr, Options::new(), 2).unwrap();
    pool.write(Batch::new().put("k", "pooled")).unwrap();
    assert_eq!(c.get("k").unwrap().as_deref(), Some("pooled"));
    let e = c.write(Batch::new().put("k", "x").upsert("people", "ada", "[]"));
    let e = e.unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::INVALID_DOCUMENT), "{e}");
    assert!(c.is_connected());
    assert_eq!(c.get("k").unwrap().as_deref(), Some("pooled"));
}

#[test]
fn the_client_refuses_what_cannot_fit_and_takes_the_largest_that_can() {
    let srv = start();
    let mut c = Client::connect(srv.server.local_addr()).unwrap();
    c.write(&Batch::new()).unwrap();
    // frame header, count, then a tag, two lengths, a 1-byte key and a value
    let room = MAX_FRAME as usize - 6 - 4 - 2 * (1 + 8 + 1);
    let half = "v".repeat(room / 2);
    let mut b = Batch::new();
    b.put("a", &half).put("b", &"v".repeat(room - room / 2));
    c.write(&b).unwrap();
    let mut over = Batch::new();
    over.put("a", &half)
        .put("b", &"v".repeat(room - room / 2 + 1));
    for (bad, says) in [
        (over, "Split it"),
        (
            {
                let mut b = Batch::new();
                (0..=MAX_BATCH_OPS).for_each(|_| {
                    b.delete("k");
                });
                b
            },
            "limit is 10000",
        ),
        (
            Batch::new().put("k", "v").upsert("a b", "x", "{}").clone(),
            "batch op 1: ",
        ),
    ] {
        match c.write(&bad) {
            Err(Error::InvalidInput(m)) => assert!(m.contains(says), "{m}"),
            other => panic!("{other:?}"),
        }
    }
    assert!(c.is_connected());
}

#[test]
fn an_old_server_gets_no_batch_and_the_error_says_to_update() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let seen = asked.clone();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        while let Ok(f) = wire::read_frame(&mut s, MAX_FRAME) {
            let r = match Request::decode(f.kind, &f.body).unwrap() {
                Request::Hello { .. } => Response::Welcome {
                    version: 3,
                    capabilities: 0,
                },
                Request::Ping => Response::Pong,
                _ => {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Response::Ok
                }
            };
            s.write_all(&r.encode(f.id)).unwrap();
        }
    });
    let mut c = Client::connect(addr).unwrap();
    match c.write(Batch::new().put("k", "v")) {
        Err(Error::Protocol(m)) => assert!(m.contains("update the server"), "{m}"),
        other => panic!("{other:?}"),
    }
    c.ping().unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

// The server commits, the answer is lost, and the client sends it again:
// same result, no error.
#[test]
fn a_batch_whose_answer_is_lost_is_sent_again() {
    let srv = start();
    let to = srv.server.local_addr();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let batches = Arc::new(AtomicUsize::new(0));
    let seen = batches.clone();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (mut client, mut server) = (client.unwrap(), TcpStream::connect(to).unwrap());
            while let Ok(f) = wire::read_frame(&mut client, MAX_FRAME) {
                let req = Request::decode(f.kind, &f.body).unwrap();
                server.write_all(&req.encode(f.id)).unwrap();
                let a = wire::read_frame(&mut server, MAX_RESPONSE_FRAME).unwrap();
                if matches!(req, Request::WriteBatch { .. })
                    && seen.fetch_add(1, Ordering::SeqCst) == 0
                {
                    break; // committed; hang up without passing the answer on
                }
                let r = Response::decode(a.kind, &a.body).unwrap();
                client.write_all(&r.encode(a.id)).unwrap();
            }
        }
    });
    let mut c = Client::connect(addr).unwrap();
    let mut b = Batch::new();
    b.put("k", "v")
        .upsert("people", "ada", "{}")
        .delete_doc("people", "bob");
    c.write(&b).unwrap();
    assert_eq!(batches.load(Ordering::SeqCst), 2);
    assert_eq!(c.get("k").unwrap().as_deref(), Some("v"));
    assert_eq!(c.get_doc("people", "ada").unwrap().as_deref(), Some("{}"));
}
