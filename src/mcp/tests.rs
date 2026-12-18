use super::*;
use std::cell::RefCell;
use std::rc::Rc;

type Sent = Rc<RefCell<Vec<Request>>>;

// a server whose database answers with `answer`, recording every request
fn server(
    writes: Writes,
    cap: usize,
    answer: impl Fn(&Request) -> Result<Response, client::Error> + 'static,
) -> (McpServer<impl Db>, Sent) {
    let sent: Sent = Rc::default();
    let log = sent.clone();
    let db = move |req: Request| {
        let r = answer(&req);
        log.borrow_mut().push(req);
        r
    };
    let cfg = Config {
        writes,
        max_result_bytes: cap,
        ..Config::default()
    };
    let mut srv = McpServer::new(db, cfg);
    srv.handle_line(INIT.as_bytes()).expect("initialized");
    (srv, sent)
}

// a server that has not seen initialize
fn uninitialized(writes: Writes) -> (McpServer<impl Db>, Sent) {
    let sent: Sent = Rc::default();
    let log = sent.clone();
    let db = move |req: Request| {
        log.borrow_mut().push(req);
        Ok(Response::Ok)
    };
    let cfg = Config {
        writes,
        ..Config::default()
    };
    (McpServer::new(db, cfg), sent)
}

fn ok_db(writes: Writes) -> (McpServer<impl Db>, Sent) {
    server(writes, DEFAULT_MAX_RESULT_BYTES, |req| {
        Ok(match req {
            Request::Collections { .. } => Response::Rows {
                rows: vec![("people".into(), String::new())],
                next: None,
            },
            Request::DocGet { .. } | Request::Get { .. } => Response::Value(None),
            _ => Response::Ok,
        })
    })
}

fn parse(line: &str) -> Value {
    json::parse(line, json::Limits::default()).unwrap()
}

fn answer(srv: &mut McpServer<impl Db>, line: &str) -> Value {
    parse(&srv.handle_line(line.as_bytes()).expect("an answer"))
}

fn call(name: &str, args: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"{name}","arguments":{args}}}}}"#
    )
}

fn error_code(v: &Value) -> i64 {
    match v.get("error").and_then(|e| e.get("code")) {
        Some(Value::Number(n)) => n.as_i64().unwrap(),
        other => panic!("no error code in {v:?}: {other:?}"),
    }
}

fn result(v: &Value) -> &Value {
    v.get("result")
        .unwrap_or_else(|| panic!("no result: {}", v.to_json()))
}

fn is_error(v: &Value) -> bool {
    result(v).get("isError") == Some(&Value::Bool(true))
}

fn text(v: &Value) -> String {
    match result(v).get("content") {
        Some(Value::Array(items)) => match items[0].get("text") {
            Some(Value::String(t)) => t.clone(),
            _ => panic!("no text"),
        },
        _ => panic!("no content"),
    }
}

fn structured(v: &Value) -> &Value {
    result(v)
        .get("structuredContent")
        .expect("structuredContent")
}

const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;

#[test]
fn malformed_json_is_a_parse_error_with_a_null_id() {
    let (mut srv, _) = ok_db(Writes::Off);
    for bad in [
        "{",
        "{\"jsonrpc\":\"2.0\",}",
        "nonsense",
        "{\"a\":1}{\"b\":2}",
    ] {
        let v = answer(&mut srv, bad);
        assert_eq!(error_code(&v), PARSE_ERROR, "{bad}");
        assert_eq!(v.get("id"), Some(&Value::Null));
    }
    // not UTF-8
    let v = parse(&srv.handle_line(&[0xff, 0xfe]).unwrap());
    assert_eq!(error_code(&v), PARSE_ERROR);
    // blank lines need no answer
    assert_eq!(srv.handle_line(b"   "), None);
    // valid JSON that isn't a request
    for bad in ["3", "\"x\"", r#"{"jsonrpc":"2.0","id":1}"#] {
        assert_eq!(error_code(&answer(&mut srv, bad)), INVALID_REQUEST, "{bad}");
    }
    let v = answer(&mut srv, r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#);
    assert_eq!(error_code(&v), INVALID_REQUEST);
    let v = answer(
        &mut srv,
        r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":[1]}"#,
    );
    assert_eq!(error_code(&v), INVALID_PARAMS);
}

#[test]
fn initialize_echoes_a_known_version_and_offers_the_newest_otherwise() {
    for (asked, want) in [
        ("2025-06-18", "2025-06-18"),
        ("2025-03-26", "2025-03-26"),
        ("2024-11-05", "2024-11-05"),
        ("2099-01-01", "2025-06-18"),
    ] {
        let (mut srv, _) = ok_db(Writes::Off);
        let v = answer(&mut srv, &INIT.replace("2025-06-18", asked));
        let r = result(&v);
        assert_eq!(r.get("protocolVersion"), Some(&s(want)));
        assert_eq!(
            r.get("capabilities").and_then(|c| c.get("tools")),
            Some(&obj(vec![("listChanged", Value::Bool(false))]))
        );
        assert_eq!(
            r.get("serverInfo").and_then(|i| i.get("name")),
            Some(&s("youdahedb-mcp"))
        );
    }
    let (mut srv, _) = ok_db(Writes::Off);
    let v = answer(&mut srv, r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#);
    assert_eq!(result(&v), &Value::Object(vec![]));
}

#[test]
fn unknown_methods_are_not_found() {
    let (mut srv, _) = ok_db(Writes::Off);
    let v = answer(
        &mut srv,
        r#"{"jsonrpc":"2.0","id":4,"method":"resources/list"}"#,
    );
    assert_eq!(error_code(&v), METHOD_NOT_FOUND);
    assert_eq!(v.get("id").unwrap().to_json(), "4");
    // an unknown tool is a bad parameter
    let v = answer(&mut srv, &call("drop_database", "{}"));
    assert_eq!(error_code(&v), INVALID_PARAMS);
}

#[test]
fn notifications_and_incoming_responses_get_no_answer() {
    let (mut srv, sent) = ok_db(Writes::All);
    for quiet in [
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}"#,
        r#"{"jsonrpc":"2.0","method":"no/such/thing"}"#,
        // even a notification naming a tool call runs nothing
        r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"kv_put","arguments":{"key":"k","value":"v"}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":"x","error":{"code":-1,"message":"no"}}"#,
    ] {
        assert_eq!(srv.handle_line(quiet.as_bytes()), None, "{quiet}");
    }
    assert!(sent.borrow().is_empty());
}

#[test]
fn ids_are_preserved_and_null_is_refused() {
    let (mut srv, _) = ok_db(Writes::Off);
    for id in [
        r#""abc""#,
        r#""""#,
        "0",
        "-3",
        "12345678901234567890123",
        "1.5",
    ] {
        let line = srv
            .handle_line(format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#).as_bytes())
            .unwrap();
        assert!(line.contains(&format!(r#""id":{id},"#)), "{line}");
    }
    for id in ["null", "true", "[1]", "{}"] {
        let v = answer(
            &mut srv,
            &format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#),
        );
        assert_eq!(error_code(&v), INVALID_REQUEST, "{id}");
        assert_eq!(v.get("id"), Some(&Value::Null));
    }
}

#[test]
fn batches_only_on_2025_03_26() {
    let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":2,"method":"nope"}]"#;
    let (mut srv, _) = ok_db(Writes::Off);
    // before initialize, and on other versions
    assert_eq!(error_code(&answer(&mut srv, batch)), INVALID_REQUEST);
    answer(&mut srv, INIT);
    assert_eq!(error_code(&answer(&mut srv, batch)), INVALID_REQUEST);

    let (mut srv, _) = ok_db(Writes::Off);
    answer(&mut srv, &INIT.replace("2025-06-18", "2025-03-26"));
    let Value::Array(items) = answer(&mut srv, batch) else {
        panic!("a batch answer is an array")
    };
    // the notification gets nothing
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].get("id").unwrap().to_json(), "1");
    assert_eq!(error_code(&items[1]), METHOD_NOT_FOUND);
    assert_eq!(
        srv.handle_line(br#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#),
        None
    );
    assert_eq!(error_code(&answer(&mut srv, "[]")), INVALID_REQUEST);
}

#[test]
fn an_oversize_line_is_skipped_and_the_next_is_served() {
    let (mut srv, _) = ok_db(Writes::Off);
    let mut input = Vec::new();
    input.extend(br#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{"pad":""#);
    input.extend(std::iter::repeat_n(b'x', MAX_LINE + 10));
    input.extend(b"\"}}\n");
    input.extend(br#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#);
    input.extend(b"\n");
    // a last line without a newline is served too
    input.extend(br#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#);
    let mut out = Vec::new();
    srv.run(
        &mut io::BufReader::with_capacity(4096, &input[..]),
        &mut out,
    )
    .unwrap();
    let out = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    let first = parse(lines[0]);
    assert_eq!(error_code(&first), INVALID_REQUEST);
    assert_eq!(first.get("id"), Some(&Value::Null));
    assert_eq!(lines[1], r#"{"jsonrpc":"2.0","id":2,"result":{}}"#);
    assert_eq!(lines[2], r#"{"jsonrpc":"2.0","id":3,"result":{}}"#);
}

#[test]
fn read_line_bounded_reads_lines_and_flags_long_ones() {
    let input = b"ab\ncdefgh\n\nij";
    let mut r = io::BufReader::with_capacity(2, &input[..]);
    let mut buf = Vec::new();
    let mut got = Vec::new();
    while let Some(ok) = read_line_bounded(&mut r, &mut buf, 4).unwrap() {
        got.push((ok, String::from_utf8(buf.clone()).unwrap()));
    }
    assert_eq!(
        got,
        [
            (true, "ab".to_string()),
            (false, String::new()),
            (true, String::new()),
            (true, "ij".to_string())
        ]
    );
}

#[test]
fn write_tools_are_off_without_the_flag() {
    let (mut srv, sent) = ok_db(Writes::Off);
    let names: Vec<Value> = srv
        .tools()
        .iter()
        .map(|t| t.get("name").unwrap().clone())
        .collect();
    for w in [
        "insert_document",
        "kv_put",
        "remove_node",
        "delete_document",
    ] {
        assert!(!names.contains(&s(w)), "{w} listed without --allow-writes");
    }
    for (tool, args) in [
        (
            "insert_document",
            r#"{"collection":"c","id":"a","document":{}}"#,
        ),
        ("kv_put", r#"{"key":"k","value":"v"}"#),
        (
            "remove_edge",
            r#"{"graph":"g","src":"a","label":"L","dst":"b"}"#,
        ),
    ] {
        let v = answer(&mut srv, &call(tool, args));
        assert!(is_error(&v));
        assert_eq!(text(&v), WRITES_OFF);
    }
    assert!(sent.borrow().is_empty(), "nothing was sent");
    // reads work
    let v = answer(&mut srv, &call("list_collections", "{}"));
    assert!(!is_error(&v));
    assert_eq!(sent.borrow().len(), 1);
}

#[test]
fn scoped_writes_reach_only_the_named_collections() {
    let scope = Writes::Collections(["people".to_string()].into());
    let (mut srv, sent) = ok_db(scope);
    let names: Vec<Value> = srv
        .tools()
        .iter()
        .map(|t| t.get("name").unwrap().clone())
        .collect();
    assert!(names.contains(&s("insert_document")));
    assert!(names.contains(&s("delete_document")));
    assert!(!names.contains(&s("kv_put")));
    assert!(!names.contains(&s("add_node")));

    let v = answer(
        &mut srv,
        &call(
            "insert_document",
            r#"{"collection":"people","id":"a","document":{"x":1}}"#,
        ),
    );
    assert!(!is_error(&v), "{}", v.to_json());
    assert_eq!(
        sent.borrow().last(),
        Some(&Request::DocInsert {
            coll: "people".into(),
            id: "a".into(),
            doc: r#"{"x":1}"#.into()
        })
    );
    let before = sent.borrow().len();
    let v = answer(
        &mut srv,
        &call(
            "upsert_document",
            r#"{"collection":"secrets","id":"a","document":{}}"#,
        ),
    );
    assert!(is_error(&v));
    assert!(text(&v).contains("\"secrets\""), "{}", text(&v));
    for (tool, args) in [
        ("kv_put", r#"{"key":"k","value":"v"}"#),
        ("add_node", r#"{"graph":"g","id":"a"}"#),
    ] {
        let v = answer(&mut srv, &call(tool, args));
        assert!(is_error(&v));
        assert!(text(&v).contains("unscoped --allow-writes"), "{}", text(&v));
    }
    assert_eq!(sent.borrow().len(), before);
}

#[test]
fn server_refusals_and_lost_answers_are_tool_errors() {
    let (mut srv, _) = server(Writes::All, DEFAULT_MAX_RESULT_BYTES, |req| match req {
        Request::Put { .. } => Err(client::Error::Server {
            code: ErrorCode::READ_ONLY,
            message: "this user is read-only; the request was not run".into(),
        }),
        Request::DocDelete { .. } => Err(client::Error::Server {
            code: ErrorCode::NOT_FOUND,
            message: "no document".into(),
        }),
        _ => Err(client::Error::Network(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "reset",
        ))),
    });
    let v = answer(&mut srv, &call("kv_put", r#"{"key":"k","value":"v"}"#));
    assert!(is_error(&v));
    assert!(text(&v).contains("READ_ONLY"), "{}", text(&v));
    let v = answer(
        &mut srv,
        &call("delete_document", r#"{"collection":"c","id":"a"}"#),
    );
    assert!(!is_error(&v));
    assert_eq!(structured(&v).get("deleted"), Some(&Value::Bool(false)));
    let v = answer(&mut srv, &call("kv_delete", r#"{"key":"k"}"#));
    assert!(is_error(&v));
    assert!(text(&v).contains("may already be applied"), "{}", text(&v));
    let v = answer(&mut srv, &call("kv_get", r#"{"key":"k"}"#));
    assert!(is_error(&v));
    assert!(!text(&v).contains("may already be applied"));
    // bad arguments are tool errors too
    for (tool, args, want) in [
        (
            "get_document",
            r#"{"collection":"c"}"#,
            "missing argument id",
        ),
        (
            "get_document",
            r#"{"collection":1,"id":"a"}"#,
            "must be a string",
        ),
        (
            "list_documents",
            r#"{"collection":"c","limit":101}"#,
            "1 to 100",
        ),
        (
            "list_documents",
            r#"{"collection":"c","limit":0}"#,
            "1 to 100",
        ),
        (
            "neighbours",
            r#"{"graph":"g","id":"a","dir":"up"}"#,
            "dir must be",
        ),
        (
            "traverse",
            r#"{"graph":"g","start":"a","hops":[]}"#,
            "1 to 16",
        ),
        (
            "insert_document",
            r#"{"collection":"c","id":"a","document":[1]}"#,
            "JSON object",
        ),
    ] {
        let v = answer(&mut srv, &call(tool, args));
        assert!(is_error(&v), "{tool}");
        assert!(text(&v).contains(want), "{tool}: {}", text(&v));
    }
}

// documents full of quotes: escaped twice in the final line, so a cap
// measured before escaping would be passed by a wide margin
fn quoted_docs(n: usize, size: usize) -> Vec<(String, String)> {
    (0..n)
        .map(|i| {
            let body = "\"".repeat(size);
            (
                format!("doc{i:03}"),
                obj(vec![("q", Value::String(body))]).to_json(),
            )
        })
        .collect()
}

#[test]
fn results_are_capped_on_the_escaped_line_at_a_row_boundary() {
    let cap = MIN_RESULT_BYTES;
    let (mut srv, _) = server(Writes::Off, cap, |req| {
        Ok(match req {
            Request::DocScan { .. } => Response::Rows {
                rows: quoted_docs(20, 100),
                next: Some("doc019".into()),
            },
            Request::DocGet { .. } => Response::Value(Some(quoted_docs(1, 50_000)[0].1.clone())),
            _ => Response::Ok,
        })
    });
    let line = srv
        .handle_line(call("list_documents", r#"{"collection":"c","limit":20}"#).as_bytes())
        .unwrap();
    assert!(line.len() <= cap, "{} > {cap}", line.len());
    let v = parse(&line);
    let st = structured(&v);
    assert_eq!(st.get("truncated"), Some(&Value::Bool(true)));
    let Some(Value::Array(docs)) = st.get("documents") else {
        panic!()
    };
    assert!(!docs.is_empty() && docs.len() < 20, "{}", docs.len());
    // next is the last row kept, so the following page starts after it
    let last = docs.last().unwrap().get("id").unwrap().clone();
    assert_eq!(st.get("next"), Some(&last));
    // every kept row is whole
    for d in docs {
        assert_eq!(
            d.get("document").and_then(|x| x.get("q")),
            Some(&s(&"\"".repeat(100)))
        );
    }
    // the text content says the same as structuredContent
    assert_eq!(&parse(&text(&v)), st);

    // one document bigger than the cap: a stub naming its size
    let line = srv
        .handle_line(call("get_document", r#"{"collection":"c","id":"a"}"#).as_bytes())
        .unwrap();
    assert!(line.len() <= cap);
    let v = parse(&line);
    let doc = structured(&v).get("document").unwrap();
    assert_eq!(doc.get("omitted"), Some(&Value::Bool(true)));
    assert_eq!(
        doc.get("bytes"),
        Some(&n(quoted_docs(1, 50_000)[0].1.len() as u64))
    );
}

#[test]
fn a_huge_row_in_a_page_is_stubbed_and_the_rest_kept() {
    let cap = 8 * 1024;
    let (mut srv, _) = server(Writes::Off, cap, |_| {
        let mut rows = quoted_docs(3, 10);
        rows[1].1 = quoted_docs(1, 20_000)[0].1.clone();
        Ok(Response::Rows { rows, next: None })
    });
    let line = srv
        .handle_line(call("list_documents", r#"{"collection":"c"}"#).as_bytes())
        .unwrap();
    assert!(line.len() <= cap);
    let v = parse(&line);
    let st = structured(&v);
    assert_eq!(st.get("truncated"), Some(&Value::Bool(false)));
    assert_eq!(st.get("next"), None);
    let Some(Value::Array(docs)) = st.get("documents") else {
        panic!()
    };
    assert_eq!(docs.len(), 3);
    assert_eq!(
        docs[1].get("document").and_then(|d| d.get("omitted")),
        Some(&Value::Bool(true))
    );
    assert_eq!(docs[1].get("id"), Some(&s("doc001")));
    assert_eq!(docs[2].get("id"), Some(&s("doc002")));
}

#[test]
fn a_traversal_over_the_cap_is_cut_and_marked_size() {
    use crate::graph::traverse::{HopStats, Path, Step};
    let cap = MIN_RESULT_BYTES;
    let (mut srv, sent) = server(Writes::Off, cap, |_| {
        let paths = (0..200)
            .map(|i| Path {
                nodes: vec!["start".into(), format!("node-{i:04}")],
                steps: vec![Step {
                    label: "KNOWS".into(),
                    dir: Dir::Out,
                }],
            })
            .collect();
        Ok(Response::Traversal(TraverseReply {
            paths,
            hops: vec![HopStats::default()],
            visits: 200,
            truncated: false,
            reason: None,
            stopped_at: None,
            max_visits: 100_000,
            max_results: 1_000,
            timeout_ms: 3_000,
            max_result_bytes: 4 << 20,
        }))
    });
    let line = srv
        .handle_line(
            call(
                "traverse",
                r#"{"graph":"g","start":"start","hops":[{"way":"out","label":"KNOWS"},{"way":"both"}],"mode":"bfs","filter":{"field":"city","equals":"Paris"},"limits":{"max_results":5000}}"#,
            )
            .as_bytes(),
        )
        .unwrap();
    assert!(line.len() <= cap);
    let v = parse(&line);
    let st = structured(&v);
    assert_eq!(st.get("truncated"), Some(&Value::Bool(true)));
    assert_eq!(st.get("reason"), Some(&s("size")));
    assert_eq!(st.get("paths_found"), Some(&n(200)));
    assert_eq!(
        sent.borrow()[0],
        Request::GraphTraverse {
            graph: "g".into(),
            start: "start".into(),
            hops: vec![
                Hop {
                    way: Way::Out,
                    label: Some("KNOWS".into())
                },
                Hop {
                    way: Way::Both,
                    label: None
                }
            ],
            mode: Mode::Bfs,
            filter: Some(("city".into(), "\"Paris\"".into())),
            max_visits: 0,
            max_results: 5000,
            timeout_ms: 0,
            max_result_bytes: cap as u32,
        }
    );
}

#[test]
fn tools_have_schemas_and_annotations() {
    let (srv, _) = ok_db(Writes::All);
    let tools = srv.tools();
    assert_eq!(tools.len(), TOOLS.len());
    let (off, _) = ok_db(Writes::Off);
    assert_eq!(off.tools().len(), 11, "the read tools");
    for t in &tools {
        let Some(Value::String(name)) = t.get("name") else {
            panic!("a name")
        };
        assert!(matches!(t.get("description"), Some(Value::String(d)) if !d.is_empty()));
        let schema = t.get("inputSchema").expect("inputSchema");
        assert_eq!(schema.get("type"), Some(&s("object")), "{name}");
        let Some(Value::Object(props)) = schema.get("properties") else {
            panic!("{name}: properties")
        };
        for p in props {
            assert!(matches!(p.1, Value::Object(_)), "{name}.{}", p.0);
        }
        let Some(Value::Array(req)) = schema.get("required") else {
            panic!("{name}: required")
        };
        for r in req {
            let Value::String(r) = r else { panic!() };
            assert!(
                props.iter().any(|(k, _)| k == r),
                "{name}: {r} required, not a property"
            );
        }
        let ann = t.get("annotations").expect("annotations");
        let hint = |k: &str| ann.get(k).cloned();
        let tool = TOOLS.iter().find(|x| x.name == name).unwrap();
        if tool.kind == Kind::Read {
            assert_eq!(hint("readOnlyHint"), Some(Value::Bool(true)), "{name}");
        } else {
            assert_eq!(hint("readOnlyHint"), Some(Value::Bool(false)), "{name}");
            assert!(tool.description.contains("may already"), "{name}");
        }
        if name.starts_with("delete") || name.starts_with("remove") || name == "kv_delete" {
            assert_eq!(hint("destructiveHint"), Some(Value::Bool(true)), "{name}");
        }
        assert!(hint("idempotentHint").is_some(), "{name}");
    }
    // the tools/list answer carries them
    let (mut srv, _) = ok_db(Writes::Off);
    let v = answer(
        &mut srv,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
    );
    let Some(Value::Array(listed)) = result(&v).get("tools") else {
        panic!()
    };
    assert_eq!(listed.len(), 11);
}

#[test]
fn every_listed_tool_has_a_handler() {
    let (mut srv, _) = ok_db(Writes::All);
    for t in TOOLS {
        let v = answer(&mut srv, &call(t.name, "{}"));
        if is_error(&v) {
            assert!(!text(&v).contains("no handler"), "{}", t.name);
        }
    }
}

#[test]
fn flags_parse() {
    let a = |v: &[&str]| parse_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let c = a(&[]).unwrap();
    assert_eq!(c.addr, "127.0.0.1:7878");
    assert_eq!(c.writes, Writes::Off);
    assert_eq!(c.max_result_bytes, DEFAULT_MAX_RESULT_BYTES);
    assert_eq!(a(&["--allow-writes"]).unwrap().writes, Writes::All);
    assert_eq!(
        a(&["--allow-writes=a,b-c"]).unwrap().writes,
        Writes::Collections(["a".to_string(), "b-c".to_string()].into())
    );
    assert!(a(&["--allow-writes=a,,b"]).is_err());
    assert!(a(&["--allow-writes=a b"]).is_err());
    assert_eq!(
        a(&["--max-result-bytes", "4096"]).unwrap().max_result_bytes,
        4096
    );
    assert!(a(&["--max-result-bytes", "4095"]).is_err());
    assert!(a(&["--max-result-bytes"]).is_err());
    assert!(a(&["--user", "agent"])
        .unwrap_err()
        .contains("--password-file"));
    assert!(a(&["--password-file", "/p"])
        .unwrap_err()
        .contains("--user"));
    assert!(a(&["--password", "x"]).is_err());
    let c = a(&[
        "--user",
        "agent",
        "--password-file",
        "/p",
        "--addr",
        "localhost:1",
    ])
    .unwrap();
    assert_eq!(c.user.as_deref(), Some("agent"));
    // a remote address needs the plaintext flag
    let remote = a(&["--addr", "10.1.2.3:7878"]).unwrap();
    assert!(Remote::new(&remote, None).unwrap_err().contains("loopback"));
    let mut ok = remote.clone();
    ok.allow_plaintext_remote = true;
    assert!(Remote::new(&ok, None).is_ok());
    assert!(Remote::new(&a(&["--addr", "[::1]:7878"]).unwrap(), None).is_ok());
}

#[test]
fn tools_are_refused_before_initialize() {
    let (mut srv, sent) = uninitialized(Writes::All);
    let v = answer(&mut srv, &call("kv_put", r#"{"key":"k","value":"v"}"#));
    assert_eq!(error_code(&v), INVALID_REQUEST);
    assert_eq!(v.get("id").unwrap().to_json(), "7");
    let v = answer(
        &mut srv,
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/list"}"#,
    );
    assert_eq!(error_code(&v), INVALID_REQUEST);
    // ping is allowed, and nothing reached the database
    let v = answer(&mut srv, r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#);
    assert_eq!(result(&v), &Value::Object(vec![]));
    assert!(sent.borrow().is_empty());
    // after initialize the same call runs
    answer(&mut srv, INIT);
    let v = answer(&mut srv, &call("kv_put", r#"{"key":"k","value":"v"}"#));
    assert!(!is_error(&v), "{}", v.to_json());
    assert_eq!(sent.borrow().len(), 1);
}

#[test]
fn hostile_inputs_get_errors_and_the_server_keeps_serving() {
    let (mut srv, sent) = ok_db(Writes::Off);
    // nesting past the parser's depth limit
    let deep = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"kv_get","arguments":{{"key":"k","x":{}1{}}}}}}}"#,
        "[".repeat(200),
        "]".repeat(200)
    );
    assert_eq!(error_code(&answer(&mut srv, &deep)), PARSE_ERROR);
    // a huge argument, under the line cap: refused by the tool, not run
    let big = "a".repeat(MAX_LINE - 200);
    let v = answer(&mut srv, &call("kv_get", &format!(r#"{{"key":"{big}"}}"#)));
    assert!(
        v.get("error").is_some() || is_error(&v),
        "a huge key is refused"
    );
    // wrong types everywhere
    for bad in [
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":7}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"kv_get","arguments":[1]}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":7}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":"x"}"#,
    ] {
        let v = answer(&mut srv, bad);
        assert!(v.get("error").is_some(), "{bad}");
    }
    for bad in [
        call("kv_get", r#"{"key":5}"#),
        call("kv_get", "{}"),
        call("list_collections", r#"{"limit":0}"#),
        call("list_collections", r#"{"limit":1e300}"#),
        call("list_collections", r#"{"limit":-1}"#),
    ] {
        assert!(is_error(&answer(&mut srv, &bad)), "{bad}");
    }
    // a duplicate key does not smuggle a second tool name past the lookup
    let v = answer(
        &mut srv,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"kv_get","name":"kv_put","arguments":{"key":"k","value":"v"}}}"#,
    );
    let wrote = sent.borrow().iter().any(|r| r.is_write());
    assert!(!wrote, "no write ran with writes off: {}", v.to_json());
    // still serving
    let v = answer(&mut srv, r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#);
    assert_eq!(result(&v), &Value::Object(vec![]));
}
