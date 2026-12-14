//! GRAPH_TRAVERSE over the wire (#99, #129): the answer matches the
//! engine's, the server clamps every limit to its own caps and says so,
//! and an answer too big for one frame is cut to fit and marked "size".
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use youdaheDB::client::{Client, Error};
use youdaheDB::env::std_env;
use youdaheDB::graph::traverse::{Hop, Limits, Mode, PropFilter, Traversal, Way};
use youdaheDB::graph::Dir;
use youdaheDB::json::{parse, Value};
use youdaheDB::server::{
    Server, ServerConfig, TRAVERSE_MAX_RESULTS, TRAVERSE_MAX_RESULT_BYTES, TRAVERSE_MAX_VISITS,
    TRAVERSE_TIMEOUT_MS,
};
use youdaheDB::wire::{ErrorCode, TraverseStop, MAX_RESPONSE_FRAME};
use youdaheDB::Engine;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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

fn start() -> Running {
    let p = std::env::temp_dir().join(format!(
        "ydb-traverse-wire-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    let dir = TestDir(p);
    let engine = Engine::open(dir.0.join("db").to_str().unwrap()).unwrap();
    let cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    Running {
        server: Server::start(engine.clone(), &std_env(), cfg).unwrap(),
        engine,
        _dir: dir,
    }
}

fn obj(text: &str) -> Value {
    parse(text, Default::default()).unwrap()
}

fn hop(way: Way, label: Option<&str>) -> Hop {
    Hop {
        way,
        label: label.map(str::to_string),
    }
}

#[test]
fn traverse_answers_like_the_engine_and_clamps_limits() {
    let r = start();
    let e = &r.engine;
    for (id, city) in [
        ("ada", "London"),
        ("bob", "Paris"),
        ("cy", "Paris"),
        ("di", "Rome"),
    ] {
        e.graph_add_node("g", id, &obj(&format!(r#"{{"city":"{city}"}}"#)))
            .unwrap();
    }
    e.graph_add_edge("g", "ada", "KNOWS", "bob", &obj("{}"))
        .unwrap();
    e.graph_add_edge("g", "bob", "KNOWS", "cy", &obj("{}"))
        .unwrap();
    e.graph_add_edge("g", "di", "KNOWS", "bob", &obj("{}"))
        .unwrap();

    let mut c = Client::connect(r.server.local_addr()).unwrap();
    let t = Traversal {
        start: "ada".into(),
        hops: vec![hop(Way::Out, Some("KNOWS")), hop(Way::Both, None)],
        mode: Mode::KHop,
        filter: None,
        limits: Limits {
            max_visits: 1_000_000,
            max_results: 100_000,
            timeout: Duration::from_secs(60),
            max_result_bytes: 16 << 20,
        },
    };
    let got = c.traverse("g", &t).unwrap();
    // the server's caps, not what was asked for
    assert_eq!(
        (
            got.max_visits,
            got.max_results,
            got.timeout_ms,
            got.max_result_bytes
        ),
        (
            TRAVERSE_MAX_VISITS,
            TRAVERSE_MAX_RESULTS,
            TRAVERSE_TIMEOUT_MS,
            TRAVERSE_MAX_RESULT_BYTES
        )
    );
    assert!(!got.truncated);
    assert_eq!(got.reason, None);
    // the same walk, run by the engine with the clamped limits
    let mut clamped = t.clone();
    clamped.limits = Limits {
        max_visits: TRAVERSE_MAX_VISITS as usize,
        max_results: TRAVERSE_MAX_RESULTS as usize,
        timeout: Duration::from_millis(TRAVERSE_TIMEOUT_MS as u64),
        max_result_bytes: TRAVERSE_MAX_RESULT_BYTES as usize,
    };
    let want = e.graph_traverse("g", &clamped).unwrap();
    assert_eq!(got.paths, want.paths);
    assert_eq!(got.visits, want.visits as u64);
    assert_eq!(got.hops.len(), want.hops.len());
    let ends: Vec<&str> = got.paths.iter().map(|p| p.end()).collect();
    assert_eq!(ends, ["cy", "ada", "di"].map(String::from).as_slice());
    assert_eq!(got.paths[1].steps[1].dir, Dir::In);

    // smaller limits are kept; a filter applies to end nodes
    let small = Traversal {
        mode: Mode::Bfs,
        filter: Some(PropFilter {
            field: "city".into(),
            equals: Value::String("Paris".into()),
        }),
        limits: Limits {
            max_visits: 50,
            max_results: 1,
            timeout: Duration::from_millis(500),
            max_result_bytes: 1000,
        },
        ..t.clone()
    };
    let got = c.traverse("g", &small).unwrap();
    assert_eq!(
        (got.max_visits, got.max_results, got.timeout_ms),
        (50, 1, 500)
    );
    assert_eq!(got.paths.len(), 1);
    assert_eq!(got.paths[0].end(), "bob");
    assert!(got.truncated);
    assert_eq!(got.reason, Some(TraverseStop::Results));

    // a missing start node, a bad label
    match c.traverse(
        "g",
        &Traversal {
            start: "zed".into(),
            ..t.clone()
        },
    ) {
        Err(Error::Server { code, .. }) => assert_eq!(code, ErrorCode::NOT_FOUND),
        other => panic!("{other:?}"),
    }
    assert!(c.is_connected());
    let bad = Traversal {
        hops: vec![hop(Way::Out, Some("no spaces"))],
        ..t.clone()
    };
    assert!(matches!(c.traverse("g", &bad), Err(Error::InvalidInput(_))));
}

#[test]
fn an_answer_too_big_for_one_frame_is_cut_and_marked_size() {
    let r = start();
    let e = &r.engine;
    // Every cap at once: 1,000 paths of 17 nodes (16 hops, the most),
    // 4,192 bytes of ids and labels each, just under the 4 MiB result-bytes
    // cap. The wire adds 136 bytes a path, which takes the answer past one
    // response frame: the server cuts the last paths and says "size".
    let id = |tag: &str, len: usize| format!("{tag}{}", "x".repeat(len - tag.len()));
    let chain: Vec<String> = (0..16).map(|i| id(&format!("c{i}-"), 244)).collect();
    for n in &chain {
        e.graph_add_node("big", n, &obj("{}")).unwrap();
    }
    for w in chain.windows(2) {
        e.graph_add_edge("big", &w[0], "N", &w[1], &obj("{}"))
            .unwrap();
    }
    for i in 0..1000 {
        let leaf = id(&format!("l{i:04}-"), 256);
        e.graph_add_node("big", &leaf, &obj("{}")).unwrap();
        e.graph_add_edge("big", chain.last().unwrap(), "L", &leaf, &obj("{}"))
            .unwrap();
    }
    let mut hops = vec![hop(Way::Out, Some("N")); 15];
    hops.push(hop(Way::Out, Some("L")));
    let t = Traversal {
        start: chain[0].clone(),
        hops,
        mode: Mode::KHop,
        filter: None,
        limits: Limits {
            max_result_bytes: TRAVERSE_MAX_RESULT_BYTES as usize,
            ..Limits::default()
        },
    };
    let full = e.graph_traverse("big", &t).unwrap();
    assert_eq!(full.paths.len(), 1000);
    assert!(!full.truncated);

    let mut c = Client::connect(r.server.local_addr()).unwrap();
    let got = c.traverse("big", &t).unwrap();
    assert!(got.truncated);
    assert_eq!(got.reason, Some(TraverseStop::Size));
    assert!(
        !got.paths.is_empty() && got.paths.len() < 1000,
        "{}",
        got.paths.len()
    );
    // what came back is the start of the engine's answer, in order
    assert_eq!(got.paths[..], full.paths[..got.paths.len()]);
    let body: usize = got
        .paths
        .iter()
        .map(youdaheDB::wire::traversal_path_len)
        .sum();
    assert!(body < MAX_RESPONSE_FRAME as usize);
    assert!(got.paths.len() > 900, "{}", got.paths.len());
    // and the connection is fine afterwards
    c.ping().unwrap();
}

#[test]
#[ignore = "desktop release acceptance: writes 100k documents"]
fn desktop_paging() {
    use youdaheDB::client::FindCond;
    let r = start();
    let mut c = Client::connect(r.server.local_addr()).unwrap();
    for n in 0..100_000 {
        r.engine
            .doc_insert(
                "people",
                &format!("{n:06}"),
                &obj(&format!(r#"{{"group":{}}}"#, n % 10)),
            )
            .unwrap();
    }
    c.create_index("people", "group").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    for stride in [1, 10] {
        let mut after = None;
        let mut n = 0;
        let mut slowest = Duration::ZERO;
        loop {
            let start = std::time::Instant::now();
            let page = if stride == 1 {
                c.doc_page("people", after.as_deref(), 100).unwrap()
            } else {
                match c.find_page(
                    "people",
                    "group",
                    &FindCond::Eq("0".into()),
                    after.as_deref(),
                    100,
                ) {
                    Err(Error::Server {
                        code: ErrorCode::INDEX_BUILDING,
                        ..
                    }) if start < deadline => {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    result => result.unwrap(),
                }
            };
            slowest = slowest.max(start.elapsed());
            assert!(page.rows.len() <= 100);
            for (id, _) in page.rows {
                assert_eq!(id, format!("{n:06}"));
                n += stride;
            }
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        assert_eq!(n, 100_000);
        eprintln!("stride={stride} slowest page {slowest:?}");
    }
    assert!(c.insert("people", "invalid", "{").is_err());
    assert_eq!(c.get_doc("people", "invalid").unwrap(), None);
}
