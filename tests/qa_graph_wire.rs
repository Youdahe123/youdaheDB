//! QA for graphs over the wire (#147): adversarial requests against a real
//! in-process server (auth, version gating, decode bounds, cursors, page
//! sizes, paging, memory budget, concurrency) and a misbehaving fake server
//! against the client's neighbours iterator.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::BTreeSet;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use youdaheDB::client::{Client, Error, Options, Retry};
use youdaheDB::env::{std_env, EnvRef, EnvStream, MemEnv};
use youdaheDB::graph::Dir;
use youdaheDB::json::Value;
use youdaheDB::scram::MIN_ITERATIONS;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::{
    self, ErrorCode, Request, Response, MAX_FRAME, MAX_RESPONSE_FRAME, MAX_VALUE_LEN,
};
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> TestDir {
        let p = std::env::temp_dir().join(format!(
            "ydb-qa-graph-wire-{}-{}",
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

const PASSWORD: &str = "correct horse";

struct Running {
    server: Server,
    engine: Engine,
    _dir: Option<TestDir>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.server.shutdown();
    }
}

impl Running {
    fn addr(&self) -> SocketAddr {
        self.server.local_addr()
    }
}

struct Setup {
    users: bool,
    // an in-memory engine: no fsync, so big setups stay fast
    mem: bool,
    budget: Option<usize>,
}

fn start(s: Setup) -> Running {
    let (engine, dir) = if s.mem {
        let m: EnvRef = Arc::new(MemEnv::new(NEXT.fetch_add(1, Ordering::SeqCst) as u64));
        (Engine::open_with_env(&m, "db").unwrap(), None)
    } else {
        let dir = TestDir::new();
        (
            Engine::open(dir.0.join("db").to_str().unwrap()).unwrap(),
            Some(dir),
        )
    };
    let users = s.users.then(|| {
        let mut u = UsersFile::new(&std_env(), MIN_ITERATIONS).unwrap();
        u.set_password(&std_env(), "alice", PASSWORD).unwrap();
        Arc::new(u)
    });
    let mut cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        users,
        ..ServerConfig::default()
    };
    if let Some(b) = s.budget {
        cfg.memory_budget = b;
    }
    Running {
        server: Server::start(engine.clone(), &std_env(), cfg).unwrap(),
        engine,
        _dir: dir,
    }
}

fn plain() -> Running {
    start(Setup {
        users: false,
        mem: true,
        budget: None,
    })
}

fn empty() -> Value {
    Value::Object(Vec::new())
}

fn client(r: &Running) -> Client {
    Client::connect_with(r.addr(), Options::new()).unwrap()
}

fn code(e: Error) -> ErrorCode {
    match e {
        Error::Server { code, .. } => code,
        other => panic!("expected a server error, got {other:?}"),
    }
}

// ---- raw connections ----

type Stream = Box<dyn EnvStream>;

fn dial(r: &Running) -> Stream {
    let s = std_env().connect(r.addr(), Duration::from_secs(2)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s
}

fn hello(version: u16, mechanism: &str) -> Request {
    Request::Hello {
        min_version: version,
        max_version: version,
        capabilities: 0,
        mechanism: mechanism.into(),
    }
}

fn connect_raw(r: &Running, version: u16) -> Stream {
    let mut s = dial(r);
    match call(&mut s, &hello(version, "NONE")) {
        Some((_, Response::Welcome { version: v, .. })) => assert_eq!(v, version),
        other => panic!("{other:?}"),
    }
    s
}

// one request and its answer, with the answer's frame size; None if the
// server closed the connection
fn call(s: &mut Stream, req: &Request) -> Option<(usize, Response)> {
    s.write_all(&req.encode(7)).ok()?;
    let f = wire::read_frame(s, MAX_RESPONSE_FRAME).ok()?;
    let len = f.body.len() + wire::HEADER_LEN;
    Some((len, Response::decode(f.kind, &f.body).unwrap()))
}

fn err_code(s: &mut Stream, req: &Request) -> ErrorCode {
    match call(s, req) {
        Some((_, Response::Error { code, .. })) => code,
        other => panic!("{req:?}: expected an error, got {other:?}"),
    }
}

fn rows(s: &mut Stream, req: &Request) -> (usize, Vec<(String, String)>, Option<String>) {
    match call(s, req) {
        Some((len, Response::Rows { rows, next })) => (len, rows, next),
        other => panic!("{req:?}: expected rows, got {other:?}"),
    }
}

fn still_up(s: &mut Stream) {
    assert_eq!(
        call(s, &Request::Ping).map(|r| r.1),
        Some(Response::Pong),
        "the connection should stay usable"
    );
}

fn nb(graph: &str, id: &str, out: bool, label: Option<&str>, after: Option<&str>) -> Request {
    Request::GraphNeighbours {
        graph: graph.into(),
        id: id.into(),
        out,
        label: label.map(str::to_string),
        after: after.map(str::to_string),
        limit: 1000,
    }
}

// one valid request of every graph kind 0x20..=0x28
fn every_graph_kind() -> Vec<Request> {
    vec![
        Request::GraphAddNode {
            graph: "g".into(),
            id: "x".into(),
            props: "{}".into(),
        },
        Request::GraphNode {
            graph: "g".into(),
            id: "a".into(),
        },
        Request::GraphRemoveNode {
            graph: "g".into(),
            id: "a".into(),
        },
        Request::GraphAddEdge {
            graph: "g".into(),
            src: "a".into(),
            label: "L".into(),
            dst: "b".into(),
            props: "{}".into(),
        },
        Request::GraphEdge {
            graph: "g".into(),
            src: "a".into(),
            label: "L".into(),
            dst: "b".into(),
        },
        Request::GraphRemoveEdge {
            graph: "g".into(),
            src: "a".into(),
            label: "L".into(),
            dst: "b".into(),
        },
        nb("g", "a", true, None, None),
        Request::Graphs {
            after: None,
            limit: 10,
        },
        Request::GraphNodes {
            graph: "g".into(),
            after: None,
            limit: 10,
        },
    ]
}

fn seed_ab(db: &Engine) {
    db.graph_add_node("g", "a", &empty()).unwrap();
    db.graph_add_node("g", "b", &empty()).unwrap();
    db.graph_add_edge("g", "a", "L", "b", &empty()).unwrap();
}

// ---- auth ----

#[test]
fn graph_requests_need_a_login() {
    let r = start(Setup {
        users: true,
        mem: true,
        budget: None,
    });
    seed_ab(&r.engine);

    // the client without a login: refused, nothing written
    let res = Client::connect_with(r.addr(), Options::new().retry(Retry::none()))
        .and_then(|mut c| c.add_node("g", "x", "{}"));
    assert_eq!(
        res.unwrap_err().code(),
        Some(ErrorCode::AUTH_FAILED),
        "no login must be refused"
    );

    // raw: a graph request before any Hello
    for req in every_graph_kind() {
        let mut s = dial(&r);
        match call(&mut s, &req) {
            Some((_, Response::Error { code, .. })) => {
                assert_eq!(code, ErrorCode::HANDSHAKE_REQUIRED, "{req:?}")
            }
            None => {}
            other => panic!("{req:?} before Hello answered {other:?}"),
        }
    }
    // raw: Hello with NONE on a server with users
    let mut s = dial(&r);
    assert_eq!(err_code(&mut s, &hello(3, "NONE")), ErrorCode::AUTH_FAILED);
    assert!(
        call(&mut s, &every_graph_kind()[0]).is_none(),
        "closed after"
    );
    // raw: SCRAM Hello, then a graph request instead of the AUTH exchange
    for req in every_graph_kind() {
        let mut s = dial(&r);
        s.write_all(&hello(3, youdaheDB::scram::MECHANISM).encode(1))
            .unwrap();
        s.write_all(&req.encode(2)).unwrap();
        // whatever comes back, it is never a successful graph answer
        while let Ok(f) = wire::read_frame(&mut s, MAX_RESPONSE_FRAME) {
            let resp = Response::decode(f.kind, &f.body).unwrap();
            assert!(
                matches!(resp, Response::Error { .. } | Response::AuthReply { .. }),
                "{req:?} mid-login answered {resp:?}"
            );
            if matches!(resp, Response::Error { .. }) {
                break;
            }
        }
    }
    // nothing changed
    assert!(r.engine.graph_node("g", "x").unwrap().is_none());
    assert!(r.engine.graph_node("g", "a").unwrap().is_some());
    assert!(r.engine.graph_edge("g", "a", "L", "b").unwrap().is_some());
}

// ---- version gating ----

#[test]
fn v1_and_v2_refuse_every_graph_kind_without_running_it() {
    let r = plain();
    seed_ab(&r.engine);
    for v in [1u16, 2] {
        let mut s = connect_raw(&r, v);
        for req in every_graph_kind() {
            assert_eq!(
                err_code(&mut s, &req),
                ErrorCode::BAD_REQUEST,
                "v{v} {req:?}"
            );
            still_up(&mut s);
        }
    }
    // none of them ran
    assert!(r.engine.graph_node("g", "x").unwrap().is_none());
    assert!(r.engine.graph_node("g", "a").unwrap().is_some());
    assert!(r.engine.graph_edge("g", "a", "L", "b").unwrap().is_some());
    // and the same requests work on version 3
    let mut s = connect_raw(&r, 3);
    let (_, rows3, _) = rows(&mut s, &nb("g", "a", true, None, None));
    assert_eq!(rows3, [("L\0b".to_string(), "{}".to_string())]);
}

// ---- decode bounds ----

#[test]
fn oversized_fields_are_too_large_and_the_connection_stays() {
    let r = plain();
    seed_ab(&r.engine);
    let mut s = connect_raw(&r, 3);
    let n = |len: usize| "n".repeat(len);
    let too_large: Vec<Request> = vec![
        Request::GraphNode {
            graph: n(513),
            id: "a".into(),
        },
        Request::GraphNode {
            graph: "g".into(),
            id: n(513),
        },
        Request::GraphAddEdge {
            graph: "g".into(),
            src: "a".into(),
            label: n(513),
            dst: "b".into(),
            props: "{}".into(),
        },
        Request::GraphAddNode {
            graph: "g".into(),
            id: "big".into(),
            props: format!(r#"{{"p":"{}"}}"#, "x".repeat(MAX_VALUE_LEN)),
        },
        Request::GraphAddEdge {
            graph: "g".into(),
            src: "a".into(),
            label: "L".into(),
            dst: "b".into(),
            props: format!(r#"{{"p":"{}"}}"#, "x".repeat(MAX_VALUE_LEN)),
        },
        nb("g", "a", true, Some(&n(65)), None),
        // longest cursor is 64 + 1 + 512
        nb(
            "g",
            "a",
            true,
            None,
            Some(&format!("{}\0{}", n(64), n(513))),
        ),
        nb("g", "a", false, None, Some(&n(5000))),
        Request::Graphs {
            after: Some(n(65)),
            limit: 10,
        },
        Request::GraphNodes {
            graph: "g".into(),
            after: Some(n(513)),
            limit: 10,
        },
        Request::GraphNodes {
            graph: n(513),
            after: None,
            limit: 10,
        },
    ];
    for req in &too_large {
        assert!(req.encode(1).len() <= MAX_FRAME as usize + 4);
        assert_eq!(err_code(&mut s, req), ErrorCode::TOO_LARGE, "{req:?}");
        still_up(&mut s);
    }
    // within the decode bounds but over the graph rules: INVALID_DOCUMENT
    let invalid: Vec<Request> = vec![
        Request::GraphNode {
            graph: n(65),
            id: "a".into(),
        },
        Request::GraphAddEdge {
            graph: "g".into(),
            src: "a".into(),
            label: n(65),
            dst: "b".into(),
            props: "{}".into(),
        },
    ];
    for req in &invalid {
        assert_eq!(
            err_code(&mut s, req),
            ErrorCode::INVALID_DOCUMENT,
            "{req:?}"
        );
        still_up(&mut s);
    }
    // the longest well-formed cursor is not too large
    let (_, rws, next) = rows(
        &mut s,
        &nb(
            "g",
            "a",
            true,
            None,
            Some(&format!("{}\0{}", n(64), n(512))),
        ),
    );
    assert!(rws.is_empty() && next.is_none());
    // the client refuses oversized properties before sending
    let mut c = client(&r);
    let big = format!(r#"{{"p":"{}"}}"#, "x".repeat(MAX_VALUE_LEN));
    assert!(matches!(
        c.add_node("g", "big", &big),
        Err(Error::InvalidInput(_))
    ));
    assert!(r.engine.graph_node("g", "big").unwrap().is_none());
    c.ping().unwrap();
}

// ---- cursors and limits ----

#[test]
fn malformed_cursors_are_invalid_document_on_one_connection() {
    let r = plain();
    seed_ab(&r.engine);
    let mut s = connect_raw(&r, 3);
    for out in [true, false] {
        for bad in [
            "no-nul",
            "A\0b\0c",
            "\0b",
            "A\0",
            "\0",
            "\0\0",
            "bad/label\0x",
            "../\0x",
            "A\0\0",
        ] {
            assert_eq!(
                err_code(&mut s, &nb("g", "a", out, None, Some(bad))),
                ErrorCode::INVALID_DOCUMENT,
                "out={out} {bad:?}"
            );
            still_up(&mut s);
        }
        // a cursor in another label than the filter
        assert_eq!(
            err_code(&mut s, &nb("g", "a", out, Some("B"), Some("A\0x"))),
            ErrorCode::INVALID_DOCUMENT
        );
        still_up(&mut s);
    }
    for bad in ["", "a\0b", "\0"] {
        let req = Request::GraphNodes {
            graph: "g".into(),
            after: Some(bad.into()),
            limit: 10,
        };
        assert_eq!(
            err_code(&mut s, &req),
            ErrorCode::INVALID_DOCUMENT,
            "{bad:?}"
        );
        still_up(&mut s);
    }
    for bad in ["", "bad/name", "a\0", "../g"] {
        let req = Request::Graphs {
            after: Some(bad.into()),
            limit: 10,
        };
        assert_eq!(
            err_code(&mut s, &req),
            ErrorCode::INVALID_DOCUMENT,
            "{bad:?}"
        );
        still_up(&mut s);
    }
}

#[test]
fn limit_zero_is_bad_request_and_a_huge_limit_is_capped() {
    let r = plain();
    seed_ab(&r.engine);
    let mut s = connect_raw(&r, 3);
    let zero = [
        Request::GraphNeighbours {
            graph: "g".into(),
            id: "a".into(),
            out: true,
            label: None,
            after: None,
            limit: 0,
        },
        Request::Graphs {
            after: None,
            limit: 0,
        },
        Request::GraphNodes {
            graph: "g".into(),
            after: None,
            limit: 0,
        },
    ];
    for req in &zero {
        assert_eq!(err_code(&mut s, req), ErrorCode::BAD_REQUEST, "{req:?}");
        still_up(&mut s);
    }
    let (_, rws, next) = rows(
        &mut s,
        &Request::GraphNodes {
            graph: "g".into(),
            after: None,
            limit: u32::MAX,
        },
    );
    assert_eq!((rws.len(), next), (2, None));
}

#[test]
fn ids_and_graphs_sharing_a_prefix_stay_apart() {
    let r = plain();
    let db = &r.engine;
    for (g, id) in [
        ("g", "a"),
        ("g", "ab"),
        ("g", "b"),
        ("g2", "a"),
        ("g-x", "a"),
    ] {
        db.graph_add_node(g, id, &empty()).unwrap();
    }
    db.graph_add_edge("g", "ab", "L", "b", &empty()).unwrap();
    db.graph_add_edge("g2", "a", "L", "a", &empty()).unwrap();
    let mut s = connect_raw(&r, 3);
    let (_, out_a, _) = rows(&mut s, &nb("g", "a", true, None, None));
    assert!(out_a.is_empty(), "{out_a:?}");
    let (_, nodes, _) = rows(
        &mut s,
        &Request::GraphNodes {
            graph: "g".into(),
            after: None,
            limit: 100,
        },
    );
    let ids: Vec<_> = nodes.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(ids, ["a", "ab", "b"]);
}

// ---- page sizes ----

#[test]
fn pages_of_big_rows_never_pass_the_response_frame() {
    let r = plain();
    let db = &r.engine;
    let label = "L".repeat(64);
    let parse = |t: &str| youdaheDB::json::parse(t, Default::default()).unwrap();
    db.graph_add_node("g", "hub", &empty()).unwrap();
    // longest ids and labels, properties near 1 MiB, and some near the
    // 4 MiB limit, so a page ends one row short of a frame overflow
    let sizes: Vec<usize> = (0..9)
        .map(|i| match i % 5 {
            0 => MAX_VALUE_LEN - 64,
            _ => (1 << 20) - 32 + i,
        })
        .collect();
    let ids: Vec<String> = (0..sizes.len())
        .map(|i| format!("{i:02}{}", "d".repeat(510)))
        .collect();
    std::thread::scope(|s| {
        for (id, size) in ids.iter().zip(&sizes) {
            let (db, label) = (db.clone(), &label);
            s.spawn(move || {
                let props = parse(&format!(r#"{{"p":"{}"}}"#, "x".repeat(size - 8)));
                db.graph_add_node("g", id, &props).unwrap();
                db.graph_add_edge("g", "hub", label, id, &props).unwrap();
            });
        }
    });
    let mut s = connect_raw(&r, 3);
    // Out, then In from the other side, then the nodes themselves
    let mut seen = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let (len, rws, next) = rows(&mut s, &nb("g", "hub", true, None, after.as_deref()));
        assert!(len <= MAX_RESPONSE_FRAME as usize, "a {len}-byte out page");
        assert!(!rws.is_empty());
        seen.extend(rws.iter().map(|(k, _)| k.clone()));
        match next {
            Some(n) => {
                assert_eq!(Some(&n), rws.last().map(|(k, _)| k));
                after = Some(n);
            }
            None => break,
        }
    }
    let want: Vec<String> = ids.iter().map(|i| format!("{label}\0{i}")).collect();
    assert_eq!(seen, want);

    let mut after: Option<String> = None;
    let mut count = 0;
    loop {
        let (len, rws, next) = rows(
            &mut s,
            &Request::GraphNodes {
                graph: "g".into(),
                after: after.clone(),
                limit: 1000,
            },
        );
        assert!(
            len <= MAX_RESPONSE_FRAME as usize,
            "a {len}-byte nodes page"
        );
        count += rws.len();
        match next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    assert_eq!(count, ids.len() + 1);
    still_up(&mut s);
}

#[test]
fn in_pages_of_long_ids_stay_within_the_frame_and_carry_no_props() {
    let r = plain();
    let db = &r.engine;
    db.graph_add_node("g", "hub", &empty()).unwrap();
    let label = "I".repeat(64);
    let n = 2_100;
    let srcs: Vec<String> = (0..n)
        .map(|i| format!("{i:05}{}", "s".repeat(507)))
        .collect();
    std::thread::scope(|s| {
        for chunk in srcs.chunks(n / 32 + 1) {
            let (db, label) = (db.clone(), &label);
            s.spawn(move || {
                for id in chunk {
                    db.graph_add_node("g", id, &empty()).unwrap();
                    db.graph_add_edge("g", id, label, "hub", &empty()).unwrap();
                }
            });
        }
    });
    let mut s = connect_raw(&r, 3);
    let mut seen = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let (len, rws, next) = rows(&mut s, &nb("g", "hub", false, None, after.as_deref()));
        assert!(len <= MAX_RESPONSE_FRAME as usize);
        assert!(rws.len() <= 1000);
        assert!(
            rws.iter().all(|(_, v)| v.is_empty()),
            "in rows carry no props"
        );
        seen.extend(rws.into_iter().map(|(k, _)| k));
        match next {
            Some(nx) => after = Some(nx),
            None => break,
        }
    }
    let want: Vec<String> = srcs.iter().map(|i| format!("{label}\0{i}")).collect();
    assert_eq!(seen, want);
}

// ---- paging ----

#[test]
fn nodes_and_graphs_page_over_a_thousand_with_next_iff_more() {
    let r = plain();
    let db = &r.engine;
    // 1,000 nodes exactly, then one more
    let ids: Vec<String> = (0..1_000).map(|i| format!("n{i:04}")).collect();
    std::thread::scope(|s| {
        for chunk in ids.chunks(63) {
            let db = db.clone();
            s.spawn(move || {
                for id in chunk {
                    db.graph_add_node("g", id, &empty()).unwrap();
                }
            });
        }
    });
    let mut s = connect_raw(&r, 3);
    let nodes = |s: &mut Stream, after: Option<&str>, limit: u32| {
        rows(
            s,
            &Request::GraphNodes {
                graph: "g".into(),
                after: after.map(str::to_string),
                limit,
            },
        )
    };
    let (_, rws, next) = nodes(&mut s, None, 1000);
    assert_eq!(rws.len(), 1000);
    assert_eq!(next, None, "exactly a full page and nothing after: no next");
    db.graph_add_node("g", "n9999", &empty()).unwrap();
    let (_, rws, next) = nodes(&mut s, None, 5000);
    assert_eq!(rws.len(), 1000, "a limit over 1000 is capped");
    assert_eq!(next.as_deref(), Some("n0999"));
    let (_, rws, next) = nodes(&mut s, next.as_deref(), 1000);
    assert_eq!((rws.len(), next), (1, None));
    // small pages whose sizes divide the total: the last full page has no next
    let mut seen = BTreeSet::new();
    let mut after: Option<String> = None;
    let mut pages = 0;
    loop {
        let (_, rws, next) = nodes(&mut s, after.as_deref(), 7);
        pages += 1;
        for (id, _) in &rws {
            assert!(seen.insert(id.clone()), "{id} twice");
        }
        match next {
            Some(n) => {
                assert_eq!(rws.len(), 7);
                assert_eq!(Some(&n), rws.last().map(|(k, _)| k));
                after = Some(n);
            }
            None => break,
        }
    }
    assert_eq!((seen.len(), pages), (1001, 143));

    // graphs: 1,000 numbered ones plus names that are prefixes of each other
    let mut names: Vec<String> = (0..1_000).map(|i| format!("g{i:04}")).collect();
    names.extend(["a", "a-b", "a_", "aa", "a-"].map(String::from));
    std::thread::scope(|s| {
        for chunk in names.chunks(63) {
            let db = db.clone();
            s.spawn(move || {
                for g in chunk {
                    db.graph_add_node(g, "x", &empty()).unwrap();
                }
            });
        }
    });
    names.push("g".into()); // from the nodes above
    names.sort();
    let graphs = |s: &mut Stream, after: Option<&str>, limit: u32| {
        rows(
            s,
            &Request::Graphs {
                after: after.map(str::to_string),
                limit,
            },
        )
    };
    let (_, rws, next) = graphs(&mut s, None, 5000);
    assert_eq!(rws.len(), 1000);
    assert_eq!(next.as_ref(), Some(&rws[999].0));
    let mut got: Vec<String> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        // 1,006 names in pages of 2: the last page is full and has no next
        let (_, rws, next) = graphs(&mut s, after.as_deref(), 2);
        got.extend(rws.iter().map(|(k, _)| k.clone()));
        match next {
            Some(n) => {
                assert_eq!(rws.len(), 2);
                after = Some(n);
            }
            None => break,
        }
    }
    assert_eq!(got, names);
    assert_eq!(client(&r).graphs().unwrap(), names);
}

// ---- concurrency ----

#[test]
fn the_neighbours_iterator_under_concurrent_writers() {
    let r = plain();
    let db = &r.engine;
    db.graph_add_node("g", "hub", &empty()).unwrap();
    // 2,400 stable edges, and 600 that a writer removes while we read
    let stable: Vec<(String, String)> = (0..2_400)
        .map(|i| (["A", "B", "C"][i % 3].to_string(), format!("s{i:05}")))
        .collect();
    let doomed: Vec<String> = (0..600).map(|i| format!("r{i:05}")).collect();
    std::thread::scope(|s| {
        for chunk in stable.chunks(100) {
            let db = db.clone();
            s.spawn(move || {
                for (l, d) in chunk {
                    db.graph_add_node("g", d, &empty()).unwrap();
                    db.graph_add_edge("g", "hub", l, d, &empty()).unwrap();
                }
            });
        }
        for chunk in doomed.chunks(100) {
            let db = db.clone();
            s.spawn(move || {
                for d in chunk {
                    db.graph_add_node("g", d, &empty()).unwrap();
                    db.graph_add_edge("g", "hub", "B", d, &empty()).unwrap();
                }
            });
        }
    });
    for i in 0..600 {
        db.graph_add_node("g", &format!("w{i:05}"), &empty())
            .unwrap();
    }
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        // writers on their own connections: add new edges, remove others
        let adder = s.spawn(|| {
            let mut c = client(&r);
            let mut i = 0;
            while !stop.load(Ordering::SeqCst) && i < 600 {
                let l = ["A", "B", "C", "D"][i % 4];
                c.add_edge("g", "hub", l, &format!("w{i:05}"), "{}")
                    .unwrap();
                i += 1;
            }
        });
        let remover = s.spawn(|| {
            let mut c = client(&r);
            for d in &doomed {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                c.remove_edge("g", "hub", "B", d).unwrap();
            }
        });
        for round in 0..5 {
            let mut c = client(&r);
            let mut seen: Vec<(String, String)> = Vec::new();
            for row in c.neighbours("g", "hub", Dir::Out, None) {
                let row = row.unwrap();
                let key = (row.label, row.id);
                if let Some(last) = seen.last() {
                    assert!(*last < key, "round {round}: {last:?} then {key:?}");
                }
                seen.push(key);
            }
            let set: BTreeSet<_> = seen.iter().cloned().collect();
            for e in &stable {
                assert!(set.contains(e), "round {round}: stable edge {e:?} missed");
            }
        }
        stop.store(true, Ordering::SeqCst);
        adder.join().unwrap();
        remover.join().unwrap();
    });
}

// ---- remove_node over one batch ----

#[test]
fn remove_node_too_large_over_the_wire_leaves_the_node_whole() {
    let r = plain();
    let db = &r.engine;
    let label = "L".repeat(64);
    let n = 14_600usize;
    // each edge's cascade costs two deletes of 8 bytes plus a key holding
    // at least the label and the 510-byte id: over 16 MiB in total
    assert!(n * 2 * (8 + 510 + 64) > 16 << 20);
    db.graph_add_node("g", "hub", &empty()).unwrap();
    let ids: Vec<String> = (0..n)
        .map(|i| format!("{i:05}{}", "x".repeat(505)))
        .collect();
    std::thread::scope(|s| {
        for chunk in ids.chunks(n / 32 + 1) {
            let (db, label) = (db.clone(), &label);
            s.spawn(move || {
                for id in chunk {
                    db.graph_add_node("g", id, &empty()).unwrap();
                    db.graph_add_edge("g", "hub", label, id, &empty()).unwrap();
                }
            });
        }
    });
    let mut c = client(&r);
    assert_eq!(
        code(c.remove_node("g", "hub").unwrap_err()),
        ErrorCode::TOO_LARGE
    );
    c.ping().unwrap();
    assert!(c.node("g", "hub").unwrap().is_some(), "the node stays");
    let mut edges = 0;
    for e in c.neighbours("g", "hub", Dir::Out, None) {
        e.unwrap();
        edges += 1;
    }
    assert_eq!(edges, n, "every edge stays");
    // a leaf at the other end still goes
    assert!(c.remove_node("g", &ids[0]).unwrap());
}

// ---- memory budget ----

#[test]
fn a_small_memory_budget_answers_busy_for_neighbours_and_nodes() {
    let r = start(Setup {
        users: false,
        mem: true,
        budget: Some(1 << 20),
    });
    seed_ab(&r.engine);
    let mut s = connect_raw(&r, 3);
    for _ in 0..3 {
        assert_eq!(
            err_code(&mut s, &nb("g", "a", true, None, None)),
            ErrorCode::BUSY
        );
        assert_eq!(
            err_code(
                &mut s,
                &Request::GraphNodes {
                    graph: "g".into(),
                    after: None,
                    limit: 10,
                }
            ),
            ErrorCode::BUSY
        );
        // small answers still go through: nothing leaked
        match call(
            &mut s,
            &Request::GraphNode {
                graph: "g".into(),
                id: "a".into(),
            },
        ) {
            Some((_, Response::Value(Some(v)))) => assert_eq!(v, "{}"),
            other => panic!("{other:?}"),
        }
        still_up(&mut s);
    }
}

#[test]
fn a_budget_for_one_page_is_given_back_after_each() {
    let budget = 2 * MAX_RESPONSE_FRAME as usize + (1 << 20);
    let r = start(Setup {
        users: false,
        mem: true,
        budget: Some(budget),
    });
    seed_ab(&r.engine);
    // concurrent connections: each answer is rows or BUSY, never anything else
    std::thread::scope(|sc| {
        for _ in 0..8 {
            sc.spawn(|| {
                let mut s = connect_raw(&r, 3);
                for _ in 0..50 {
                    match call(&mut s, &nb("g", "a", true, None, None)) {
                        Some((_, Response::Rows { rows, .. })) => assert_eq!(rows.len(), 1),
                        Some((_, Response::Error { code, .. })) => {
                            assert_eq!(code, ErrorCode::BUSY)
                        }
                        other => panic!("{other:?}"),
                    }
                }
            });
        }
    });
    // afterwards every reservation is back: sequential pages all succeed
    let mut s = connect_raw(&r, 3);
    for _ in 0..50 {
        let (_, rws, _) = rows(&mut s, &nb("g", "a", true, None, None));
        assert_eq!(rws.len(), 1);
        rows(
            &mut s,
            &Request::GraphNodes {
                graph: "g".into(),
                after: None,
                limit: 10,
            },
        );
    }
}

// ---- a misbehaving server ----

fn fake(handler: impl Fn(TcpStream) + Send + Sync + 'static) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let accepts = Arc::new(AtomicUsize::new(0));
    let a = accepts.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(s) = s else { return };
            a.fetch_add(1, Ordering::SeqCst);
            let h = handler.clone();
            std::thread::spawn(move || h(s));
        }
    });
    (addr, accepts)
}

fn read_req(s: &mut TcpStream) -> Option<(u32, Request)> {
    let f = wire::read_frame(s, MAX_FRAME).ok()?;
    Some((f.id, Request::decode(f.kind, &f.body).ok()?))
}

// a v3 server that answers neighbours requests from `pages` in turn (the
// last one repeating), counting them
// a page as a fake server sends it: row keys and `next`
type FakePage = (Vec<&'static str>, Option<&'static str>);

fn bad_neighbours(pages: Vec<FakePage>) -> (SocketAddr, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let (addr, _) = fake(move |mut s| {
        let Some((id, Request::Hello { .. })) = read_req(&mut s) else {
            return;
        };
        let w = Response::Welcome {
            version: 3,
            capabilities: 0,
        };
        let _ = s.write_all(&w.encode(id));
        while let Some((id, req)) = read_req(&mut s) {
            let r = match req {
                Request::GraphNeighbours { .. } => {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    let (rows, next) = &pages[n.min(pages.len() - 1)];
                    Response::Rows {
                        rows: rows.iter().map(|k| (k.to_string(), "{}".into())).collect(),
                        next: next.map(str::to_string),
                    }
                }
                Request::Ping => Response::Pong,
                _ => Response::Ok,
            };
            let _ = s.write_all(&r.encode(id));
        }
    });
    (addr, calls)
}

#[test]
fn a_misbehaving_server_makes_the_neighbours_iterator_fail_not_loop() {
    let cases: Vec<(&str, Vec<FakePage>)> = vec![
        ("out of order", vec![(vec!["B\0x", "A\0y"], None)]),
        ("no NUL", vec![(vec!["A\0x", "Ay"], None)]),
        ("duplicate in a page", vec![(vec!["A\0x", "A\0x"], None)]),
        ("empty page with a cursor", vec![(vec![], Some("A\0x"))]),
        (
            "cursor not the last row",
            vec![(vec!["A\0x", "A\0y"], Some("A\0x"))],
        ),
        (
            "the same page again",
            vec![(vec!["A\0x", "A\0y"], Some("A\0y"))],
        ),
        (
            "a page going backwards",
            vec![(vec!["B\0x"], Some("B\0x")), (vec!["A\0z"], Some("A\0z"))],
        ),
    ];
    for (what, pages) in cases {
        let (addr, calls) = bad_neighbours(pages);
        let mut c = Client::connect_with(addr, Options::new().retry(Retry::none())).unwrap();
        let mut errors = 0;
        let mut items = 0;
        for row in c.neighbours("g", "hub", Dir::Out, None).take(100) {
            items += 1;
            match row {
                Ok(_) => {}
                Err(Error::Protocol(_)) => errors += 1,
                Err(e) => panic!("{what}: {e:?}"),
            }
        }
        assert_eq!(errors, 1, "{what}: exactly one protocol error");
        assert!(items < 10, "{what}: {items} items: it looped");
        assert!(calls.load(Ordering::SeqCst) <= 2, "{what}: kept asking");
    }
}
