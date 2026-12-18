//! The window's data connection: one logged-in client to the server the
//! window talks to (the local sidecar or a remote project), used by the data
//! browser and the query editor. Every call goes through the engine's own
//! client library; nothing here knows the wire format.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use youdaheDB::client::{self, Client, FindCond, Options, Retry};
use youdaheDB::wire::ErrorCode;

use crate::sidecar::Sidecar;

/// A page is at most this many rows; the server caps pages at 1000 too.
const MAX_PAGE: u32 = 1000;

#[derive(Clone)]
pub struct Db {
    sidecar: Sidecar,
    pending: Arc<Mutex<std::collections::HashMap<u32, Option<Interrupt>>>>,
    query: Option<u32>,
    conn: Arc<Mutex<Option<(String, Client)>>>,
}

/// An error as the window shows it. `code` is the server's error name when
/// the server answered one; `message` is its text, verbatim.
#[derive(Serialize, Debug)]
pub struct DbError {
    pub code: Option<&'static str>,
    pub message: String,
}

impl DbError {
    fn new(message: impl Into<String>) -> DbError {
        DbError {
            code: None,
            message: message.into(),
        }
    }
}

fn code_name(c: ErrorCode) -> &'static str {
    match c {
        ErrorCode::BAD_FRAME => "BAD_FRAME",
        ErrorCode::BAD_REQUEST => "BAD_REQUEST",
        ErrorCode::TOO_LARGE => "TOO_LARGE",
        ErrorCode::UNSUPPORTED_VERSION => "UNSUPPORTED_VERSION",
        ErrorCode::HANDSHAKE_REQUIRED => "HANDSHAKE_REQUIRED",
        ErrorCode::AUTH_FAILED => "AUTH_FAILED",
        ErrorCode::ENGINE => "ENGINE",
        ErrorCode::BUSY => "BUSY",
        ErrorCode::SHUTTING_DOWN => "SHUTTING_DOWN",
        ErrorCode::CONFLICT => "CONFLICT",
        ErrorCode::NOT_FOUND => "NOT_FOUND",
        ErrorCode::INVALID_DOCUMENT => "INVALID_DOCUMENT",
        ErrorCode::INDEX_BUILDING => "INDEX_BUILDING",
        _ => "ERROR",
    }
}

impl From<client::Error> for DbError {
    fn from(e: client::Error) -> DbError {
        match e {
            client::Error::Server { code, message } => DbError {
                code: Some(code_name(code)),
                message,
            },
            client::Error::Network(e) => DbError {
                code: Some("NETWORK"),
                message: e.to_string(),
            },
            e => DbError::new(e.to_string()),
        }
    }
}

pub type DbResult<T> = Result<T, DbError>;

/// A page of rows and how long the request took.
#[derive(Serialize)]
pub struct Rows {
    pub rows: Vec<(String, String)>,
    pub next: Option<String>,
    pub ms: f64,
}

/// One value (a document or a key's value) and how long it took.
#[derive(Serialize)]
pub struct One {
    pub value: Option<String>,
    pub ms: f64,
}

#[derive(Serialize)]
pub struct Index {
    pub path: String,
    /// The server's state JSON, e.g. `{"state":"ready"}`.
    pub state: String,
}

/// A FIND condition from the window. Values are JSON text of scalars.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Cond {
    Eq {
        value: String,
    },
    Range {
        lower: Option<String>,
        lower_inclusive: bool,
        upper: Option<String>,
        upper_inclusive: bool,
    },
}

impl From<Cond> for FindCond {
    fn from(c: Cond) -> FindCond {
        match c {
            Cond::Eq { value } => FindCond::Eq(value),
            Cond::Range {
                lower,
                lower_inclusive,
                upper,
                upper_inclusive,
            } => FindCond::Range {
                lower: lower.map(|v| (v, lower_inclusive)),
                upper: upper.map(|v| (v, upper_inclusive)),
            },
        }
    }
}

fn limit(n: u32) -> u32 {
    n.clamp(1, MAX_PAGE)
}

fn timed<T>(f: impl FnOnce() -> client::Result<T>) -> client::Result<(T, f64)> {
    let t = Instant::now();
    let v = f()?;
    Ok((v, t.elapsed().as_secs_f64() * 1000.0))
}

impl Db {
    pub fn new(sidecar: Sidecar) -> Db {
        Db {
            sidecar,
            pending: Default::default(),
            query: None,
            conn: Arc::new(Mutex::new(None)),
        }
    }

    /// Runs `f` on the connection to the current server, opening it (and
    /// logging in) first if the server changed or the last one broke.
    /// Calls are serialized: one connection answers one request at a time.
    fn with<T>(&self, f: impl FnOnce(&mut Client) -> client::Result<T>) -> DbResult<T> {
        let Some(ep) = self.sidecar.endpoint() else {
            return Err(DbError {
                code: Some("OFFLINE"),
                message: "the local server isn't running".into(),
            });
        };
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_none_or(|(k, _)| *k != ep.key) {
            *guard = None;
            let mut opts = Options::new()
                .retry(Retry {
                    attempts: if self.query.is_some() { 1 } else { 2 },
                    base: Duration::from_millis(100),
                    max: Duration::from_millis(300),
                })
                .connect_timeout(Duration::from_secs(3))
                .io_timeout(Duration::from_secs(30));
            if let Some((user, password)) = &ep.login {
                opts = opts.login(user, password);
            }
            let c = Client::connect_with(ep.addr.as_str(), opts)
                .map_err(|e| prefix(&ep.addr, e.into()))?;
            *guard = Some((ep.key, c));
        }
        let (_, c) = guard.as_mut().expect("connected above");
        if let Some(id) = self.query {
            let interrupt = c
                .interrupt_handle()
                .map_err(|e| DbError::new(e.to_string()))?;
            let mut pending = self.pending.lock().unwrap();
            let slot = pending
                .get_mut(&id)
                .ok_or_else(|| DbError::new("Query cancelled"))?;
            *slot = Some(Box::new(interrupt));
        }
        f(c).map_err(DbError::from)
    }

    pub fn collections(&self) -> DbResult<Vec<String>> {
        self.with(|c| c.collections())
    }

    pub fn docs(&self, coll: &str, after: Option<&str>, n: u32) -> DbResult<Rows> {
        self.with(|c| timed(|| c.doc_page(coll, after, limit(n))))
            .map(|(p, ms)| Rows {
                rows: p.rows,
                next: p.next,
                ms,
            })
    }

    pub fn get_doc(&self, coll: &str, id: &str) -> DbResult<One> {
        self.with(|c| timed(|| c.get_doc(coll, id)))
            .map(|(value, ms)| One { value, ms })
    }

    pub fn insert(&self, coll: &str, id: &str, json: &str) -> DbResult<()> {
        self.with(|c| c.insert(coll, id, json))
    }

    pub fn replace(&self, coll: &str, id: &str, json: &str) -> DbResult<()> {
        self.with(|c| c.replace(coll, id, json))
    }

    pub fn patch(&self, coll: &str, id: &str, patch: &str) -> DbResult<String> {
        self.with(|c| c.patch(coll, id, patch))
    }

    /// `false` if the document was already gone.
    pub fn delete_doc(&self, coll: &str, id: &str) -> DbResult<bool> {
        self.with(|c| c.delete_doc(coll, id))
    }

    pub fn indexes(&self, coll: &str) -> DbResult<Vec<Index>> {
        self.with(|c| c.indexes(coll)).map(|rows| {
            rows.into_iter()
                .map(|(path, state)| Index { path, state })
                .collect()
        })
    }

    pub fn create_index(&self, coll: &str, path: &str) -> DbResult<()> {
        self.with(|c| c.create_index(coll, path))
    }

    pub fn drop_index(&self, coll: &str, path: &str) -> DbResult<()> {
        self.with(|c| c.drop_index(coll, path))
    }

    pub fn find(
        &self,
        coll: &str,
        path: &str,
        cond: Cond,
        after: Option<&str>,
        n: u32,
    ) -> DbResult<Rows> {
        let cond = FindCond::from(cond);
        self.with(|c| timed(|| c.find_page(coll, path, &cond, after, limit(n))))
            .map(|(p, ms)| Rows {
                rows: p.rows,
                next: p.next,
                ms,
            })
    }

    pub fn kv_get(&self, key: &str) -> DbResult<One> {
        self.with(|c| timed(|| c.get(key)))
            .map(|(value, ms)| One { value, ms })
    }

    pub fn kv_scan(&self, start: Option<&str>, end: Option<&str>, n: u32) -> DbResult<Rows> {
        self.with(|c| timed(|| c.scan_page(start, end, limit(n))))
            .map(|(p, ms)| Rows {
                rows: p.rows,
                next: p.next,
                ms,
            })
    }
}

fn prefix(addr: &str, mut e: DbError) -> DbError {
    e.message = format!("{addr}: {}", e.message);
    e
}

#[derive(Serialize)]
pub struct SqlRows {
    rows: Vec<String>,
    scanned: i64,
    affected: i64,
}

type Interrupt = Box<dyn FnOnce() + Send>;

#[derive(Deserialize)]
pub struct Walk {
    graph: String,
    start: String,
    depth: usize,
    direction: String,
    label: Option<String>,
    limit: usize,
}

#[derive(Serialize)]
pub struct Paths {
    rows: Vec<(String, String)>,
    visits: u64,
    stopped: Option<String>,
}

impl Db {
    // Editor reads have a dedicated socket. Interrupting one must never
    // close a concurrent insert or drop the browser's session.
    pub fn begin(&self, id: u32) -> Db {
        self.pending.lock().unwrap().insert(id, None);
        let mut db = self.clone();
        db.query = Some(id);
        db.conn = Default::default();
        db
    }

    pub fn finish(&self, id: u32, cancel: bool) {
        let interrupt = self.pending.lock().unwrap().remove(&id).flatten();
        if cancel {
            if let Some(f) = interrupt {
                f();
            }
        }
    }

    pub fn graph_save(
        &self,
        graph: String,
        node: String,
        edge: Option<(String, String)>,
        props: String,
    ) -> DbResult<()> {
        self.with(|c| match edge {
            Some((label, dst)) => c.add_edge(&graph, &node, &label, &dst, &props),
            None => c.add_node(&graph, &node, &props),
        })
    }

    pub fn sql(&self, statement: &str) -> DbResult<SqlRows> {
        use youdaheDB::json::{parse, Limits, Value};
        let raw = self.with(|c| c.sql(statement, "[]"))?;
        let parsed = parse(
            &raw,
            Limits {
                max_depth: 70,
                max_items: 2_000_000,
                ..Default::default()
            },
        )
        .map_err(|e| DbError::new(e.to_string()))?;
        let Some(Value::Array(rows)) = parsed.get("rows") else {
            return Err(DbError::new("Invalid SQL reply"));
        };
        let number = |name| match parsed.get(name) {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
            _ => 0,
        };
        Ok(SqlRows {
            rows: rows.iter().map(Value::to_json).collect(),
            scanned: number("scanned"),
            affected: number("affected"),
        })
    }

    pub fn walk(&self, w: Walk) -> DbResult<Paths> {
        use youdaheDB::graph::{
            traverse::{Hop, Limits, Mode, Traversal, Way, MAX_HOPS},
            Dir,
        };
        if !(1..=MAX_HOPS).contains(&w.depth) {
            return Err(DbError::new("Invalid depth"));
        }
        let way = match w.direction.as_str() {
            "in" => Way::In,
            "out" => Way::Out,
            "both" => Way::Both,
            _ => return Err(DbError::new("Invalid direction")),
        };
        let t = Traversal {
            start: w.start,
            hops: (0..w.depth)
                .map(|_| Hop {
                    way,
                    label: w.label.clone(),
                })
                .collect(),
            mode: Mode::Bfs,
            filter: None,
            limits: Limits {
                max_results: w.limit.clamp(1, 1000),
                ..Default::default()
            },
        };
        let result = self.with(|c| c.traverse(&w.graph, &t))?;
        let rows = result
            .paths
            .into_iter()
            .map(|p| {
                let mut path = p.nodes.first().cloned().unwrap_or_default();
                for (step, node) in p.steps.iter().zip(p.nodes.iter().skip(1)) {
                    path += &match step.dir {
                        Dir::Out => format!(" —{}→ {node}", step.label),
                        Dir::In => format!(" ←{}— {node}", step.label),
                    };
                }
                (p.end().to_owned(), path)
            })
            .collect();
        Ok(Paths {
            rows,
            visits: result.visits,
            stopped: result.reason.map(|r| format!("{r:?}")),
        })
    }
}

#[cfg(test)]
mod acceptance {
    use super::*;
    use std::{fs, thread};

    fn ready(s: &Sidecar) {
        let start = Instant::now();
        while s.endpoint().is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "startup failed: {:?}",
                s.snapshot().error
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    #[ignore = "requires the bundled server and loopback access"]
    fn fresh_desktop() {
        let root = std::env::temp_dir().join(format!("ydb-desktop-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut s = Sidecar::new(root.clone());
        s.test_binary(
            std::env::var_os("YOUDAHEDB_TEST_SERVER")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::current_exe()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .join("youdahedb-server")
                }),
        );
        struct Stop(Sidecar);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.stop();
            }
        }
        let guard = Stop(s.clone());
        s.start();
        ready(&s);
        // credential.json names the port the server picked (Client.desktop())
        let port: u64 = s
            .snapshot()
            .addr
            .unwrap()
            .rsplit_once(':')
            .unwrap()
            .1
            .parse()
            .unwrap();
        let start = Instant::now();
        loop {
            let saved: serde_json::Value = fs::read_to_string(root.join("credential.json"))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            if saved["port"] == port {
                assert_eq!(saved["user"], "admin");
                assert_eq!(saved["pid"], s.snapshot().pid.unwrap());
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "{saved}");
            thread::sleep(Duration::from_millis(20));
        }
        let db = Db::new(s.clone());
        assert!(db.collections().unwrap().is_empty());
        assert!(s.switch_database("../bad".into(), true).is_err());
        s.switch_database("demo".into(), true).unwrap();
        ready(&s);
        assert!(s.switch_database("demo".into(), true).is_err());
        db.insert("people", "ada", r#"{"age":25}"#).unwrap();
        assert!(db.replace("people", "ada", "{").is_err());
        db.create_index("people", "age").unwrap();
        let start = Instant::now();
        loop {
            match db.find("people", "age", Cond::Eq { value: "25".into() }, None, 100) {
                Err(e)
                    if e.code == Some("INDEX_BUILDING")
                        && start.elapsed() < Duration::from_secs(5) =>
                {
                    thread::sleep(Duration::from_millis(20))
                }
                r => {
                    assert_eq!(r.unwrap().rows[0].0, "ada");
                    break;
                }
            }
        }
        for id in ["ada", "bob", "cy"] {
            db.graph_save("friends".into(), id.into(), None, "{}".into())
                .unwrap();
        }
        for (src, dst) in [("ada", "bob"), ("bob", "cy")] {
            db.graph_save(
                "friends".into(),
                src.into(),
                Some(("knows".into(), dst.into())),
                "{}".into(),
            )
            .unwrap();
        }
        let r = db
            .sql("SELECT id, age FROM people WHERE age >= 18")
            .unwrap();
        assert_eq!(r.scanned, 1);
        assert_eq!(r.rows, vec![r#"{"id":"ada","age":25}"#]);
        let q = db.begin(1);
        let r = q
            .walk(Walk {
                graph: "friends".into(),
                start: "ada".into(),
                depth: 2,
                direction: "out".into(),
                label: None,
                limit: 100,
            })
            .unwrap();
        assert_eq!(r.rows[1].0, "cy");
        db.finish(1, false);
        let q = db.begin(2);
        let (tx, rx) = std::sync::mpsc::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            q.with(|c| {
                tx.send(()).unwrap();
                wait.recv().unwrap();
                c.collections()
            })
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        db.finish(2, true);
        resume.send(()).unwrap();
        assert!(worker.join().unwrap().is_err());
        assert_eq!(db.collections().unwrap(), vec!["people"]);
        s.switch_database("local".into(), false).unwrap();
        ready(&s);
        assert!(db.collections().unwrap().is_empty());
        s.switch_database("demo".into(), false).unwrap();
        ready(&s);
        assert_eq!(
            db.get_doc("people", "ada").unwrap().value.unwrap(),
            r#"{"age":25}"#
        );
        // after switching databases the file names the newest server's port
        let port: u64 = s
            .snapshot()
            .addr
            .unwrap()
            .rsplit_once(':')
            .unwrap()
            .1
            .parse()
            .unwrap();
        let saved = |root: &std::path::Path| -> serde_json::Value {
            serde_json::from_str(&fs::read_to_string(root.join("credential.json")).unwrap())
                .unwrap()
        };
        let start = Instant::now();
        while saved(&root)["port"] != port {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(20));
        }
        // a clean stop leaves the login and drops the port
        drop(guard);
        let after = saved(&root);
        assert_eq!(after["user"], "admin");
        assert!(after.get("port").is_none(), "{after}");
        fs::remove_dir_all(root).unwrap();
    }
}
