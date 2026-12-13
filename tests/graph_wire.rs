//! Graphs over the wire (#147): every graph request through a real server
//! with login, paging limits, and version gating.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use youdaheDB::client::{Client, Error, Options};
use youdaheDB::env::{std_env, EnvRef, EnvStream};
use youdaheDB::graph::Dir;
use youdaheDB::scram::MIN_ITERATIONS;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::{self, ErrorCode, Request, Response, MAX_RESPONSE_FRAME};
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> TestDir {
        let p = std::env::temp_dir().join(format!(
            "ydb-graph-wire-{}-{}",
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
    engine: Engine,
    _dir: TestDir,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.server.shutdown();
    }
}

fn start(users: bool) -> Running {
    let dir = TestDir::new();
    let engine = Engine::open(dir.0.join("db").to_str().unwrap()).unwrap();
    let users = users.then(|| {
        let mut u = UsersFile::new(&env(), MIN_ITERATIONS).unwrap();
        u.set_password(&env(), "alice", PASSWORD).unwrap();
        Arc::new(u)
    });
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        users,
        ..ServerConfig::default()
    };
    Running {
        server: Server::start(engine.clone(), &env(), cfg).unwrap(),
        engine,
        _dir: dir,
    }
}

fn client(r: &Running) -> Client {
    Client::connect_with(
        r.server.local_addr(),
        Options::new().login("alice", PASSWORD),
    )
    .unwrap()
}

fn code(e: Error) -> ErrorCode {
    match e {
        Error::Server { code, .. } => code,
        other => panic!("expected a server error, got {other:?}"),
    }
}

#[test]
fn every_graph_request_round_trips_with_login() {
    let r = start(true);
    let mut c = client(&r);
    c.add_node("social", "ada", r#"{"name": "Ada"}"#).unwrap();
    c.add_node("social", "bob", "{}").unwrap();
    assert_eq!(
        c.node("social", "ada").unwrap().unwrap(),
        r#"{"name":"Ada"}"#
    );
    assert_eq!(c.node("social", "nobody").unwrap(), None);
    c.add_edge("social", "ada", "FOLLOWS", "bob", r#"{"since":2020}"#)
        .unwrap();
    assert_eq!(
        c.edge("social", "ada", "FOLLOWS", "bob").unwrap().unwrap(),
        r#"{"since":2020}"#
    );
    // an edge to a missing node is refused, naming it
    match c.add_edge("social", "ada", "FOLLOWS", "zed", "{}") {
        Err(Error::Server { code, message }) => {
            assert_eq!(code, ErrorCode::NOT_FOUND);
            assert!(message.contains("zed"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    let out: Vec<_> = c
        .neighbours("social", "ada", Dir::Out, None)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(
        (out[0].label.as_str(), out[0].id.as_str()),
        ("FOLLOWS", "bob")
    );
    assert_eq!(out[0].props.as_deref(), Some(r#"{"since":2020}"#));
    let inn: Vec<_> = c
        .neighbours("social", "bob", Dir::In, Some("FOLLOWS"))
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!((inn[0].id.as_str(), inn[0].props.clone()), ("ada", None));
    let nodes = c.nodes_page("social", None, 10).unwrap();
    assert_eq!(
        nodes
            .rows
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["ada", "bob"]
    );
    assert_eq!(nodes.next, None);
    assert_eq!(c.graphs().unwrap(), ["social"]);
    assert!(c.remove_edge("social", "ada", "FOLLOWS", "bob").unwrap());
    assert!(!c.remove_edge("social", "ada", "FOLLOWS", "bob").unwrap());
    assert!(c.remove_node("social", "ada").unwrap());
    assert!(!c.remove_node("social", "ada").unwrap());
    // bad input is the server's INVALID_DOCUMENT, or refused before sending
    assert_eq!(
        code(c.add_node("social", "x", "[1]").unwrap_err()),
        ErrorCode::INVALID_DOCUMENT
    );
    assert!(matches!(
        c.add_node("bad/name", "x", "{}"),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn a_three_thousand_edge_hub_pages_whole_in_order() {
    let r = start(false);
    let db = &r.engine;
    let empty = youdaheDB::json::Value::Object(Vec::new());
    db.graph_add_node("g", "hub", &empty).unwrap();
    let mut want: Vec<(String, String)> = (0..3_000)
        .map(|i| (["A", "B", "C"][i % 3].to_string(), format!("n{i:05}")))
        .collect();
    // three pages of 1,000. Every edge locks the hub, so edge writes are
    // serial, one fsync each: more edges only make this slower
    std::thread::scope(|s| {
        for chunk in want.chunks(3_000 / 64 + 1) {
            let (db, empty) = (db.clone(), &empty);
            s.spawn(move || {
                for (l, d) in chunk {
                    db.graph_add_node("g", d, empty).unwrap();
                    db.graph_add_edge("g", "hub", l, d, empty).unwrap();
                }
            });
        }
    });
    let mut c = Client::connect_with(r.server.local_addr(), Options::new()).unwrap();
    want.sort();
    let got: Vec<_> = c
        .neighbours("g", "hub", Dir::Out, None)
        .map(|n| {
            let n = n.unwrap();
            (n.label, n.id)
        })
        .collect();
    assert_eq!(got.len(), 3_000);
    assert_eq!(got, want, "every edge, in (label, id) order, once");
    let only_b = c
        .neighbours("g", "hub", Dir::Out, Some("B"))
        .filter(|n| n.as_ref().unwrap().label == "B")
        .count();
    assert_eq!(only_b, want.iter().filter(|(l, _)| l == "B").count());
    // a cursor in another label than the filter is refused
    let e = c
        .neighbours_page("g", "hub", Dir::Out, Some("C"), Some("A\0n00000"), 10)
        .unwrap_err();
    assert_eq!(code(e), ErrorCode::INVALID_DOCUMENT);
    // and nodes page whole too
    let mut ids = BTreeSet::new();
    let mut after: Option<String> = None;
    loop {
        let p = c.nodes_page("g", after.as_deref(), 1000).unwrap();
        for (id, _) in &p.rows {
            assert!(ids.insert(id.clone()), "{id} twice");
        }
        match p.next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    assert_eq!(ids.len(), 3_001);
}

#[test]
fn big_properties_never_push_a_page_past_the_frame_limit() {
    let r = start(false);
    let mut c = Client::connect_with(r.server.local_addr(), Options::new()).unwrap();
    c.add_node("g", "s", "{}").unwrap();
    // each just under 1 MiB: four fit a page, a fifth would overflow it
    let big = format!(r#"{{"pad":"{}"}}"#, "x".repeat((1 << 20) - 64));
    for i in 0..9 {
        let d = format!("d{i}");
        c.add_node("g", &d, "{}").unwrap();
        c.add_edge("g", "s", "L", &d, &big).unwrap();
    }
    let mut seen = 0;
    let mut after: Option<String> = None;
    loop {
        // raw, to measure the frame
        let req = Request::GraphNeighbours {
            graph: "g".into(),
            id: "s".into(),
            out: true,
            label: None,
            after: after.clone(),
            limit: 1000,
        };
        let (len, resp) = raw_frame(&r, &req);
        assert!(len <= MAX_RESPONSE_FRAME as usize, "a {len}-byte frame");
        let Response::Rows { rows, next } = resp else {
            panic!("{resp:?}")
        };
        assert!(!rows.is_empty());
        seen += rows.len();
        match next {
            Some(n) => {
                assert_eq!(Some(&n), rows.last().map(|(k, _)| k));
                after = Some(n);
            }
            None => break,
        }
    }
    assert_eq!(seen, 9);
}

#[test]
fn malformed_cursors_and_old_connections_are_refused() {
    let r = start(false);
    let nb = |after: &str| Request::GraphNeighbours {
        graph: "g".into(),
        id: "s".into(),
        out: true,
        label: None,
        after: Some(after.into()),
        limit: 10,
    };
    for bad in ["no-nul", "A\0b\0c", "\0b", "A\0"] {
        assert_eq!(
            raw_call(&r, 3, &nb(bad)),
            ErrorCode::INVALID_DOCUMENT,
            "{bad:?}"
        );
    }
    // a version 2 connection: every graph kind is BAD_REQUEST, and the
    // connection stays usable
    let mut s = connect_raw(&r, 2);
    for req in [
        Request::GraphNode {
            graph: "g".into(),
            id: "s".into(),
        },
        Request::Graphs {
            after: None,
            limit: 1,
        },
        nb("A\0b"),
    ] {
        match round_trip(&mut s, &req).1 {
            Response::Error { code, .. } => assert_eq!(code, ErrorCode::BAD_REQUEST),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(round_trip(&mut s, &Request::Ping).1, Response::Pong);
}

// ---- raw connections ----

fn connect_raw(r: &Running, version: u16) -> Box<dyn EnvStream> {
    let mut s = env()
        .connect(r.server.local_addr(), Duration::from_secs(2))
        .unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let hello = Request::Hello {
        min_version: version,
        max_version: version,
        capabilities: 0,
        mechanism: "NONE".into(),
    };
    match round_trip(&mut s, &hello).1 {
        Response::Welcome { version: v, .. } => assert_eq!(v, version),
        other => panic!("{other:?}"),
    }
    s
}

fn round_trip(s: &mut Box<dyn EnvStream>, req: &Request) -> (usize, Response) {
    s.write_all(&req.encode(7)).unwrap();
    let f = wire::read_frame(s, MAX_RESPONSE_FRAME).unwrap();
    assert_eq!(f.id, 7);
    let len = f.body.len() + wire::HEADER_LEN;
    (len, Response::decode(f.kind, &f.body).unwrap())
}

fn raw_frame(r: &Running, req: &Request) -> (usize, Response) {
    round_trip(&mut connect_raw(r, 3), req)
}

fn raw_call(r: &Running, version: u16, req: &Request) -> ErrorCode {
    match round_trip(&mut connect_raw(r, version), req).1 {
        Response::Error { code, .. } => code,
        other => panic!("expected an error, got {other:?}"),
    }
}
