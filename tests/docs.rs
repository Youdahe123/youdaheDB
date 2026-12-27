//! JSON documents (#127) over the wire: protocol v2 negotiation, every
//! document request, and the Rust client against a real server.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use youdaheDB::client::{Client, Error};
use youdaheDB::env::std_env;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::wire::{self, kind, ErrorCode, Request, Response, MAX_RESPONSE_FRAME};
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
        "ydb-docs-{}-{}",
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

// a raw connection that says Hello with a version range
fn raw(addr: SocketAddr, min: u16, max: u16) -> (TcpStream, Response) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let hello = Request::Hello {
        min_version: min,
        max_version: max,
        capabilities: 0,
        mechanism: "NONE".into(),
    };
    s.write_all(&hello.encode(1)).unwrap();
    let r = read(&mut s);
    (s, r)
}

fn read(s: &mut TcpStream) -> Response {
    let f = wire::read_frame(s, MAX_RESPONSE_FRAME).unwrap();
    Response::decode(f.kind, &f.body).unwrap()
}

fn call(s: &mut TcpStream, id: u32, req: &Request) -> Response {
    s.write_all(&req.encode(id)).unwrap();
    read(s)
}

fn code(r: &Response) -> ErrorCode {
    match r {
        Response::Error { code, .. } => *code,
        other => panic!("expected an error, got {other:?}"),
    }
}

#[test]
fn the_server_picks_the_newest_common_version() {
    let srv = start();
    let addr = srv.server.local_addr();
    for (min, max, want) in [
        (1, 1, 1),
        (1, 2, 2),
        (2, 2, 2),
        (3, 3, 3),
        (4, 4, 4),
        (1, 9, 4),
        (3, 9, 4),
    ] {
        let (_s, r) = raw(addr, min, max);
        assert!(
            matches!(r, Response::Welcome { version, .. } if version == want),
            "{min}..{max}: {r:?}"
        );
    }
    for (min, max) in [(5, 9), (0, 0)] {
        let (mut s, r) = raw(addr, min, max);
        assert_eq!(code(&r), ErrorCode::UNSUPPORTED_VERSION, "{min}..{max}");
        // and the server closes
        let mut b = [0u8; 1];
        assert!(matches!(s.read(&mut b), Ok(0) | Err(_)));
    }
}

#[test]
fn a_version_1_session_refuses_documents_but_keeps_going() {
    let srv = start();
    let (mut s, _) = raw(srv.server.local_addr(), 1, 1);
    let r = call(
        &mut s,
        2,
        &Request::Collections {
            after: None,
            limit: 10,
        },
    );
    assert_eq!(code(&r), ErrorCode::BAD_REQUEST);
    assert!(matches!(&r, Response::Error { message, .. } if message.contains("version 2")));
    assert_eq!(call(&mut s, 3, &Request::Ping), Response::Pong);
}

#[test]
fn every_document_request_over_the_wire() {
    let srv = start();
    let (mut s, _) = raw(srv.server.local_addr(), 1, 2);
    let ins = |id: &str, doc: &str| Request::DocInsert {
        coll: "users".into(),
        id: id.into(),
        doc: doc.into(),
    };
    assert_eq!(
        call(&mut s, 2, &ins("1", r#" { "name" : "Ada" } "#)),
        Response::Ok
    );
    assert_eq!(code(&call(&mut s, 3, &ins("1", "{}"))), ErrorCode::CONFLICT);
    assert_eq!(
        code(&call(&mut s, 4, &ins("2", "[1]"))),
        ErrorCode::INVALID_DOCUMENT
    );
    let r = call(&mut s, 5, &ins("2", r#"{"a":1,}"#));
    assert!(
        matches!(&r, Response::Error { code, message } if *code == ErrorCode::INVALID_DOCUMENT && message.contains("byte")),
        "{r:?}"
    );
    let get = |id: &str| Request::DocGet {
        coll: "users".into(),
        id: id.into(),
    };
    assert_eq!(
        call(&mut s, 6, &get("1")),
        Response::Value(Some(r#"{"name":"Ada"}"#.into())),
        "stored normalized"
    );
    assert_eq!(call(&mut s, 7, &get("9")), Response::Value(None));
    let patch = Request::DocPatch {
        coll: "users".into(),
        id: "1".into(),
        patch: r#"{"age":36}"#.into(),
    };
    assert_eq!(
        call(&mut s, 8, &patch),
        Response::Value(Some(r#"{"name":"Ada","age":36}"#.into()))
    );
    let rep = Request::DocReplace {
        coll: "users".into(),
        id: "9".into(),
        doc: "{}".into(),
    };
    assert_eq!(code(&call(&mut s, 9, &rep)), ErrorCode::NOT_FOUND);
    let up = Request::DocUpsert {
        coll: "users".into(),
        id: "9".into(),
        doc: "{}".into(),
    };
    assert_eq!(call(&mut s, 10, &up), Response::Ok);
    let bad_coll = Request::DocGet {
        coll: "no spaces".into(),
        id: "1".into(),
    };
    assert_eq!(
        code(&call(&mut s, 11, &bad_coll)),
        ErrorCode::INVALID_DOCUMENT
    );
    let scan = |after: Option<&str>, limit| Request::DocScan {
        coll: "users".into(),
        after: after.map(Into::into),
        limit,
    };
    match call(&mut s, 12, &scan(None, 1)) {
        Response::Rows { rows, next } => {
            assert_eq!(
                rows,
                vec![("1".into(), r#"{"name":"Ada","age":36}"#.into())]
            );
            assert_eq!(next.as_deref(), Some("1"));
        }
        r => panic!("{r:?}"),
    }
    match call(&mut s, 13, &scan(Some("1"), 5)) {
        Response::Rows { rows, next } => {
            assert_eq!(rows, vec![("9".into(), "{}".into())]);
            assert_eq!(next, None);
        }
        r => panic!("{r:?}"),
    }
    let del = Request::DocDelete {
        coll: "users".into(),
        id: "9".into(),
    };
    assert_eq!(call(&mut s, 14, &del), Response::Ok);
    assert_eq!(code(&call(&mut s, 15, &del)), ErrorCode::NOT_FOUND);
    assert_eq!(
        call(
            &mut s,
            16,
            &Request::Collections {
                after: None,
                limit: 10
            }
        ),
        Response::Rows {
            rows: vec![("users".into(), String::new())],
            next: None
        }
    );
    // the key-value API can't see or touch them
    let kv = call(
        &mut s,
        17,
        &Request::Scan {
            start: None,
            end: None,
            limit: 100,
        },
    );
    assert_eq!(
        kv,
        Response::Rows {
            rows: vec![],
            next: None
        }
    );
    let sneaky = Request::Put {
        key: "\0d\0users\u{0}1".into(),
        value: "{}".into(),
    };
    assert_eq!(code(&call(&mut s, 18, &sneaky)), ErrorCode::BAD_REQUEST);
    assert_eq!(call(&mut s, 19, &Request::Ping), Response::Pong);
}

#[test]
fn malformed_document_bodies_are_refused() {
    let srv = start();
    let (mut s, _) = raw(srv.server.local_addr(), 2, 2);
    for (k, body) in [
        (kind::DOC_INSERT, vec![]),
        (kind::DOC_GET, vec![1, 0, 0, 0, b'a']),
        (kind::DOC_SCAN, vec![1, 0, 0, 0, b'a', 0, 0, 0, 0, 0]),
        (kind::DOC_SCAN, vec![1, 0, 0, 0, b'a', 7]),
        (kind::COLLECTIONS, vec![0]),
        (kind::COLLECTIONS, vec![0, 0, 0, 0, 0]),
    ] {
        let mut f = Vec::new();
        f.extend(((6 + body.len()) as u32).to_le_bytes());
        f.push(k);
        f.push(0);
        f.extend(9u32.to_le_bytes());
        f.extend(&body);
        s.write_all(&f).unwrap();
        assert_eq!(code(&read(&mut s)), ErrorCode::BAD_REQUEST, "kind {k:#x}");
    }
    assert_eq!(call(&mut s, 2, &Request::Ping), Response::Pong);
}

#[test]
fn the_client_does_documents() {
    let srv = start();
    let mut c = Client::connect(srv.server.local_addr()).unwrap();
    assert_eq!(c.protocol_version(), 4);
    c.insert("users", "ada", r#"{"name":"Ada"}"#).unwrap();
    let e = c.insert("users", "ada", "{}").unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::CONFLICT));
    assert!(!e.is_transient());
    assert_eq!(
        c.get_doc("users", "ada").unwrap().as_deref(),
        Some(r#"{"name":"Ada"}"#)
    );
    assert_eq!(c.get_doc("users", "nobody").unwrap(), None);
    assert_eq!(
        c.patch("users", "ada", r#"{"lang":"en"}"#).unwrap(),
        r#"{"name":"Ada","lang":"en"}"#
    );
    assert_eq!(
        c.replace("users", "zed", "{}").unwrap_err().code(),
        Some(ErrorCode::NOT_FOUND)
    );
    c.upsert("users", "zed", r#"{"z":1}"#).unwrap();
    for i in 0..2500 {
        c.insert("many", &format!("{i:05}"), &format!(r#"{{"i":{i}}}"#))
            .unwrap();
    }
    let ids: Vec<String> = c.docs("many").map(|r| r.unwrap().0).collect();
    assert_eq!(ids.len(), 2500, "pages across the 1000-row cap");
    assert!(ids.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(c.collections().unwrap(), ["many", "users"]);
    assert!(c.delete_doc("users", "zed").unwrap());
    assert!(!c.delete_doc("users", "zed").unwrap());
    // checked before sending
    assert!(matches!(
        c.insert("bad name", "1", "{}"),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        c.get_doc("users", ""),
        Err(Error::InvalidInput(_))
    ));
    // plain keys and documents don't mix
    c.put("users", "a plain key").unwrap();
    assert_eq!(c.get("users").unwrap().as_deref(), Some("a plain key"));
}

#[test]
fn doc_pages_stop_at_the_byte_cap() {
    let srv = start();
    let mut c = Client::connect(srv.server.local_addr()).unwrap();
    let big = format!(r#"{{"s":"{}"}}"#, "a".repeat(1_500_000));
    for id in ["1", "2", "3", "4", "5"] {
        c.insert("big", id, &big).unwrap();
    }
    let p = c.doc_page("big", None, 1000).unwrap();
    // 4 MiB a page: two 1.5 MB documents fit, a third doesn't
    assert_eq!(p.rows.len(), 2);
    assert_eq!(p.next.as_deref(), Some("2"));
    assert_eq!(p.rows[0].1, big);
    assert_eq!(c.docs("big").count(), 5);
}

#[test]
fn collections_page() {
    let srv = start();
    let mut c = Client::connect(srv.server.local_addr()).unwrap();
    for i in 0..1100 {
        c.insert(&format!("c{i:04}"), "1", "{}").unwrap();
    }
    let all = c.collections().unwrap();
    assert_eq!(all.len(), 1100, "past one 1000-name page");
    assert!(all.windows(2).all(|w| w[0] < w[1]));
    let (mut s, _) = raw(srv.server.local_addr(), 2, 2);
    match call(
        &mut s,
        2,
        &Request::Collections {
            after: Some("c0997".into()),
            limit: 2,
        },
    ) {
        Response::Rows { rows, next } => {
            let names: Vec<_> = rows.into_iter().map(|(n, _)| n).collect();
            assert_eq!(names, ["c0998", "c0999"]);
            assert_eq!(next.as_deref(), Some("c0999"));
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn the_client_says_when_the_server_is_too_old() {
    // a server that only speaks version 1: welcome with 1, then answer
    // anything with BAD_REQUEST
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let f = wire::read_frame(&mut s, 1 << 20).unwrap();
        s.write_all(
            &Response::Welcome {
                version: 1,
                capabilities: 0,
            }
            .encode(f.id),
        )
        .unwrap();
        let mut b = [0u8; 64];
        let _ = s.read(&mut b);
    });
    let mut c = Client::connect(addr).unwrap();
    assert_eq!(c.protocol_version(), 1);
    match c.get_doc("users", "1") {
        Err(Error::Protocol(m)) => assert!(m.contains("version 2"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_page_filled_by_one_document_still_has_a_cursor() {
    let srv = start();
    let mut c = Client::connect(srv.server.local_addr()).unwrap();
    // id + text right at the 4 MiB page budget
    let near = format!(r#"{{"x":"{}"}}"#, "a".repeat(4 * 1024 * 1024 - 9));
    c.upsert("big", "a", &near).unwrap();
    c.upsert("big", "b", "{}").unwrap();
    let p = c.doc_page("big", None, 1000).unwrap();
    assert_eq!(p.rows.len(), 1);
    assert_eq!(p.next.as_deref(), Some("a"), "more rows follow");
    let ids: Vec<String> = c.docs("big").map(|r| r.unwrap().0).collect();
    assert_eq!(ids, ["a", "b"]);
}

// ---- indexes (#128) ----

fn wait_ready(c: &mut Client, coll: &str) {
    let t = std::time::Instant::now();
    while c
        .indexes(coll)
        .unwrap()
        .iter()
        .any(|(_, s)| !s.contains("\"ready\""))
    {
        assert!(t.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn indexes_and_find_over_the_wire() {
    use youdaheDB::client::FindCond;
    let srv = start();
    let mut c = Client::connect(srv.server.local_addr()).unwrap();
    for i in 0..1500 {
        c.insert(
            "people",
            &format!("p{i:04}"),
            &format!(
                r#"{{"age":{},"city":"{}"}}"#,
                i % 90,
                ["Oslo", "Lima"][i % 2]
            ),
        )
        .unwrap();
    }
    c.create_index("people", "age").unwrap();
    assert_eq!(
        c.create_index("people", "age").unwrap_err().code(),
        Some(ErrorCode::CONFLICT)
    );
    c.create_index("people", "city").unwrap();
    wait_ready(&mut c, "people");
    let ids = |c: &mut Client, path: &str, cond: FindCond| -> Vec<String> {
        c.find("people", path, cond).map(|r| r.unwrap().0).collect()
    };
    assert_eq!(ids(&mut c, "age", FindCond::Eq("30".into())).len(), 17);
    // 1500 rows: past one page
    assert_eq!(
        ids(
            &mut c,
            "city",
            FindCond::Range {
                lower: Some(("\"A\"".into(), true)),
                upper: None
            }
        )
        .len(),
        1500
    );
    let teens = ids(
        &mut c,
        "age",
        FindCond::Range {
            lower: Some(("13".into(), true)),
            upper: Some(("20".into(), false)),
        },
    );
    assert_eq!(teens.len(), 7 * 17);
    // a page and its cursor
    let p = c
        .find_page("people", "age", &FindCond::Eq("0".into()), None, 5)
        .unwrap();
    assert_eq!(p.rows.len(), 5);
    let p2 = c
        .find_page(
            "people",
            "age",
            &FindCond::Eq("0".into()),
            p.next.as_deref(),
            100,
        )
        .unwrap();
    assert_eq!(p.rows.len() + p2.rows.len(), 17);
    assert!(p2.next.is_none());
    // errors
    assert_eq!(
        c.find_page("people", "name", &FindCond::Eq("1".into()), None, 5)
            .unwrap_err()
            .code(),
        Some(ErrorCode::NOT_FOUND)
    );
    assert_eq!(
        c.find_page("people", "age", &FindCond::Eq("[1]".into()), None, 5)
            .unwrap_err()
            .code(),
        Some(ErrorCode::INVALID_DOCUMENT)
    );
    assert_eq!(
        c.create_index("people", "bad path!").unwrap_err().code(),
        Some(ErrorCode::INVALID_DOCUMENT)
    );
    c.drop_index("people", "city").unwrap();
    assert_eq!(
        c.drop_index("people", "city").unwrap_err().code(),
        Some(ErrorCode::NOT_FOUND)
    );
    let paths: Vec<String> = c
        .indexes("people")
        .unwrap()
        .into_iter()
        .filter(|(_, s)| !s.contains("dropping"))
        .map(|(p, _)| p)
        .collect();
    assert_eq!(paths, ["age"]);
}

#[test]
fn malformed_index_bodies_are_refused() {
    let srv = start();
    let (mut s, _) = raw(srv.server.local_addr(), 2, 2);
    let name = |n: &str| {
        let mut b = (n.len() as u32).to_le_bytes().to_vec();
        b.extend(n.as_bytes());
        b
    };
    let find = |tail: &[u8]| {
        let mut b = name("c");
        b.extend(name("a"));
        b.extend(tail);
        b
    };
    for (k, body) in [
        (kind::CREATE_INDEX, name("c")),
        (kind::INDEXES, vec![]),
        (kind::FIND, find(&[2])),
        (kind::FIND, find(&[1, 0, 7])),
        (kind::FIND, find(&[0, 1, 0, 0, 0, b'1', 0, 0, 0, 0, 0])),
        (
            kind::FIND,
            find(&[0, 1, 0, 0, 0, b'1', 0, 1, 0, 0, 0, 0, 9]),
        ),
    ] {
        let mut f = Vec::new();
        f.extend(((6 + body.len()) as u32).to_le_bytes());
        f.push(k);
        f.push(0);
        f.extend(9u32.to_le_bytes());
        f.extend(&body);
        s.write_all(&f).unwrap();
        assert_eq!(code(&read(&mut s)), ErrorCode::BAD_REQUEST, "kind {k:#x}");
    }
    assert_eq!(call(&mut s, 2, &Request::Ping), Response::Pong);
    // and refused on a version 1 session
    let (mut s1, _) = raw(srv.server.local_addr(), 1, 1);
    let r = call(&mut s1, 2, &Request::Indexes { coll: "c".into() });
    assert_eq!(code(&r), ErrorCode::BAD_REQUEST);
}
