//! Graphs of nodes and labelled edges (#97), stored as reserved keys in the
//! engine so an adjacency list is one prefix scan.
//!
//! - a graph:         `\0g\0<graph>` → `{}`, written with its first node
//! - a node:          `\0gn\0<graph>\0<id>` → its properties, a JSON object
//! - an outgoing edge: `\0ge\0<graph>\0<src>\0<label>\0<dst>` → its properties
//! - an incoming edge: `\0gr\0<graph>\0<dst>\0<label>\0<src>` → empty
//!
//! Graph names and labels are `[A-Za-z0-9_-]`, 1–64 characters; node ids are
//! 1–512 bytes of UTF-8 without NUL. NUL appears in no component, so it
//! separates them unambiguously, and since it sorts below every other
//! character the prefix `\0ge\0<graph>\0<src>\0` lists a node's outgoing
//! edges in (label, dst) order, and `\0gr\0<graph>\0<dst>\0` its incoming
//! edges in (label, src) order.
//!
//! An edge is two keys. Adding or removing one writes both in one engine
//! batch, so after a crash both are there or neither is. Removing a node
//! deletes it and both keys of every edge naming it, also in one batch.
//!
//! Writes take this module's own stripe locks, one per (graph, node id):
//! adding an edge locks both ends and checks both nodes exist, and removing
//! a node locks it while it collects its edges and commits. So an edge can't
//! be added to a node mid-removal and left dangling. Graph stripes are taken
//! in ascending order, before any engine lock, and never together with the
//! document stripes.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::sync::{Mutex, MutexGuard};

use crate::engine::{Engine, WriteBatch};
use crate::json::{self, Limits, Value};

/// Lock stripes for graph writes.
pub const STRIPES: usize = 64;
/// Longest graph name or edge label, in characters.
pub const MAX_NAME_LEN: usize = 64;
/// Longest node id, in bytes.
pub const MAX_ID_LEN: usize = 512;
/// Largest stored properties object: its normalized JSON, in bytes.
pub const MAX_PROPS_LEN: usize = crate::record::MAX_VALUE_LEN;

const GRAPH: &str = "\0g\0";
const NODE: &str = "\0gn\0";
const OUT: &str = "\0ge\0";
const IN: &str = "\0gr\0";

/// What can go wrong with a graph operation, apart from I/O.
#[derive(Debug)]
pub enum GraphError {
    /// A bad graph name, node id, label or properties object.
    Invalid(String),
    /// An edge names a node that doesn't exist.
    NotFound(String),
    /// Removing the node would delete this many edges, more than one
    /// atomic batch holds. Remove some of its edges first.
    TooLarge(usize),
    /// The engine failed.
    Io(io::Error),
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GraphError::Invalid(m) => f.write_str(m),
            GraphError::NotFound(id) => write!(f, "no node with id {id:?}"),
            GraphError::TooLarge(n) => write!(
                f,
                "removing this node deletes {n} edges, more than one atomic write holds; remove some of its edges first"
            ),
            GraphError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for GraphError {}

impl From<io::Error> for GraphError {
    fn from(e: io::Error) -> Self {
        GraphError::Io(e)
    }
}

pub type GraphResult<T> = Result<T, GraphError>;

/// An edge as its outgoing key names it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    pub src: String,
    pub label: String,
    pub dst: String,
}

// ---- keys ----

pub(crate) fn graph_key(graph: &str) -> String {
    format!("{GRAPH}{graph}")
}

pub(crate) fn node_key(graph: &str, id: &str) -> String {
    format!("{NODE}{graph}\0{id}")
}

pub(crate) fn out_key(graph: &str, src: &str, label: &str, dst: &str) -> String {
    format!("{OUT}{graph}\0{src}\0{label}\0{dst}")
}

pub(crate) fn in_key(graph: &str, dst: &str, label: &str, src: &str) -> String {
    format!("{IN}{graph}\0{dst}\0{label}\0{src}")
}

/// Every outgoing edge of `id`, in (label, dst) order.
pub(crate) fn out_prefix(graph: &str, id: &str) -> String {
    format!("{OUT}{graph}\0{id}\0")
}

/// Every incoming edge of `id`, in (label, src) order.
pub(crate) fn in_prefix(graph: &str, id: &str) -> String {
    format!("{IN}{graph}\0{id}\0")
}

// the first key after every key starting with `prefix`; prefixes here end
// in NUL, so bumping it to \u{1} is exact
fn prefix_end(prefix: &str) -> String {
    let mut s = prefix.to_string();
    let last = s.pop();
    debug_assert_eq!(last, Some('\0'), "graph prefixes end in NUL");
    s.push('\u{1}');
    s
}

// splits the rest of a key after its tag and graph into exactly `n` parts
fn parts<'a>(key: &'a str, tag: &str, graph: &str, n: usize) -> Option<Vec<&'a str>> {
    let rest = key
        .strip_prefix(tag)?
        .strip_prefix(graph)?
        .strip_prefix('\0')?;
    let p: Vec<&str> = rest.split('\0').collect();
    (p.len() == n && p.iter().all(|s| !s.is_empty())).then_some(p)
}

/// Parses an outgoing-edge key of `graph`.
pub(crate) fn parse_out(graph: &str, key: &str) -> Option<Edge> {
    let p = parts(key, OUT, graph, 3)?;
    Some(Edge {
        src: p[0].into(),
        label: p[1].into(),
        dst: p[2].into(),
    })
}

/// Parses an incoming-edge key of `graph`.
pub(crate) fn parse_in(graph: &str, key: &str) -> Option<Edge> {
    let p = parts(key, IN, graph, 3)?;
    Some(Edge {
        dst: p[0].into(),
        label: p[1].into(),
        src: p[2].into(),
    })
}

/// Parses a node key of `graph` into its id.
pub(crate) fn parse_node<'a>(graph: &str, key: &'a str) -> Option<&'a str> {
    parts(key, NODE, graph, 1).map(|p| p[0])
}

// ---- checks ----

fn check_name(what: &str, s: &str) -> GraphResult<()> {
    if s.is_empty()
        || s.len() > MAX_NAME_LEN
        || !s
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err(GraphError::Invalid(format!(
            "{what} {s:?}: use 1 to {MAX_NAME_LEN} letters, digits, '_' or '-'"
        )));
    }
    Ok(())
}

/// Checks a graph name.
pub fn check_graph(graph: &str) -> GraphResult<()> {
    check_name("graph name", graph)
}

/// Checks an edge label.
pub fn check_label(label: &str) -> GraphResult<()> {
    check_name("edge label", label)
}

/// Checks a node id.
pub fn check_id(id: &str) -> GraphResult<()> {
    if id.is_empty() || id.len() > MAX_ID_LEN || id.contains('\0') {
        return Err(GraphError::Invalid(format!(
            "node id: use 1 to {MAX_ID_LEN} bytes, without NUL"
        )));
    }
    Ok(())
}

// the stored text of a properties object, within the limits a read parses
// it with
fn stored(props: &Value) -> GraphResult<String> {
    if !matches!(props, Value::Object(_)) {
        return Err(GraphError::Invalid(
            "properties must be a JSON object, like {\"name\": \"Ada\"}".into(),
        ));
    }
    let limits = Limits::default();
    let (depth, items) = props.shape();
    if depth > limits.max_depth || items > limits.max_items {
        return Err(GraphError::Invalid(format!(
            "properties nest {depth} deep with {items} items, over the limits of {} and {}",
            limits.max_depth, limits.max_items
        )));
    }
    let text = props.to_json();
    if text.len() > MAX_PROPS_LEN {
        return Err(GraphError::Invalid(format!(
            "properties are {} bytes as stored, over the limit of {MAX_PROPS_LEN}",
            text.len()
        )));
    }
    Ok(text)
}

fn load(text: &str) -> GraphResult<Value> {
    let read = Limits {
        max_depth: Limits::default().max_depth,
        max_bytes: usize::MAX,
        max_items: usize::MAX,
    };
    json::parse(text, read).map_err(|e| {
        GraphError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("stored graph properties don't parse: {e}"),
        ))
    })
}

// ---- locks ----

/// The graph stripe locks, shared by every clone of an engine.
pub(crate) struct Locks {
    stripes: Vec<Mutex<()>>,
    // first nodes take this too, so a graph is registered once
    registry: Mutex<()>,
}

impl Default for Locks {
    fn default() -> Self {
        Locks {
            stripes: (0..STRIPES).map(|_| Mutex::new(())).collect(),
            registry: Mutex::new(()),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Held stripes; dropping releases them.
pub(crate) struct Held<'a> {
    _first: MutexGuard<'a, ()>,
    _second: Option<MutexGuard<'a, ()>>,
}

impl Locks {
    fn index(graph: &str, id: &str) -> usize {
        // FNV-1a: fixed, so it needs no randomness
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in graph.bytes().chain([0]).chain(id.bytes()) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        (h % STRIPES as u64) as usize
    }

    /// Locks one node.
    pub(crate) fn one(&self, graph: &str, id: &str) -> Held<'_> {
        Held {
            _first: lock(&self.stripes[Self::index(graph, id)]),
            _second: None,
        }
    }

    /// Locks two nodes, in ascending stripe order so two callers locking
    /// the same pair the other way round can't deadlock.
    pub(crate) fn two(&self, graph: &str, a: &str, b: &str) -> Held<'_> {
        let (i, j) = (Self::index(graph, a), Self::index(graph, b));
        let (lo, hi) = (i.min(j), i.max(j));
        let first = lock(&self.stripes[lo]);
        let second = (lo != hi).then(|| lock(&self.stripes[hi]));
        Held {
            _first: first,
            _second: second,
        }
    }
}

// a batch the engine refuses is over its size limit: every key and value
// here was checked against the per-entry limits already
fn batch_error(e: io::Error, edges: usize) -> GraphError {
    if e.kind() == io::ErrorKind::InvalidInput {
        GraphError::TooLarge(edges)
    } else {
        GraphError::Io(e)
    }
}

// ---- operations ----

impl Engine {
    // every key in [start, end): collected, so the scan's read lock is
    // dropped before the caller writes
    fn keys_in(&self, prefix: &str) -> io::Result<Vec<String>> {
        let end = prefix_end(prefix);
        let scan = self.scan_range_system(Some(prefix), Some(&end))?;
        let keys = scan
            .iter()?
            .map(|r| r.map(|(k, _)| k))
            .collect::<io::Result<Vec<_>>>()?;
        Ok(keys)
    }

    /// Adds a node, or replaces the properties of one that exists.
    pub fn graph_add_node(&self, graph: &str, id: &str, props: &Value) -> GraphResult<()> {
        check_graph(graph)?;
        check_id(id)?;
        let text = stored(props)?;
        let _g = self.graph_locks().one(graph, id);
        let mut batch = WriteBatch::new();
        batch.put(&node_key(graph, id), &text);
        let gk = graph_key(graph);
        // graph keys are never deleted, so a registered graph stays so
        // without the registry lock; a future drop-graph must take it
        let _registry = if self.get_system(&gk)?.is_none() {
            let r = lock(&self.graph_locks().registry);
            if self.get_system(&gk)?.is_none() {
                batch.put(&gk, "{}");
            }
            Some(r)
        } else {
            None
        };
        self.write_system(batch)?;
        Ok(())
    }

    /// A node's properties, or `None` if it doesn't exist.
    pub fn graph_node(&self, graph: &str, id: &str) -> GraphResult<Option<Value>> {
        check_graph(graph)?;
        check_id(id)?;
        self.get_system(&node_key(graph, id))?
            .map(|t| load(&t))
            .transpose()
    }

    /// Adds an edge, or replaces the properties of one that exists. Both
    /// nodes must exist: otherwise [`GraphError::NotFound`] names the
    /// missing one and nothing is written.
    pub fn graph_add_edge(
        &self,
        graph: &str,
        src: &str,
        label: &str,
        dst: &str,
        props: &Value,
    ) -> GraphResult<()> {
        check_graph(graph)?;
        check_id(src)?;
        check_label(label)?;
        check_id(dst)?;
        let text = stored(props)?;
        let _g = self.graph_locks().two(graph, src, dst);
        for id in [src, dst] {
            if self.get_system(&node_key(graph, id))?.is_none() {
                return Err(GraphError::NotFound(id.to_string()));
            }
        }
        let mut batch = WriteBatch::new();
        batch
            .put(&out_key(graph, src, label, dst), &text)
            .put(&in_key(graph, dst, label, src), "");
        Ok(self.write_system(batch)?)
    }

    /// Removes an edge; `false` if there was none.
    pub fn graph_remove_edge(
        &self,
        graph: &str,
        src: &str,
        label: &str,
        dst: &str,
    ) -> GraphResult<bool> {
        check_graph(graph)?;
        check_id(src)?;
        check_label(label)?;
        check_id(dst)?;
        let _g = self.graph_locks().two(graph, src, dst);
        let ok = out_key(graph, src, label, dst);
        if self.get_system(&ok)?.is_none() {
            return Ok(false);
        }
        let mut batch = WriteBatch::new();
        batch.delete(&ok).delete(&in_key(graph, dst, label, src));
        self.write_system(batch)?;
        Ok(true)
    }

    // adds both keys of every edge out of (or into) `id` to the cascade
    fn collect(&self, graph: &str, id: &str, out: bool, c: &mut Cascade) -> GraphResult<()> {
        let prefix = if out {
            out_prefix(graph, id)
        } else {
            in_prefix(graph, id)
        };
        let end = prefix_end(&prefix);
        let scan = self.scan_range_system(Some(&prefix), Some(&end))?;
        for row in scan.iter()? {
            let (k, _) = row?;
            let (e, twin) = if out {
                let e = parse_out(graph, &k).ok_or_else(|| damaged(&k))?;
                let t = in_key(graph, &e.dst, &e.label, &e.src);
                (e, t)
            } else {
                let e = parse_in(graph, &k).ok_or_else(|| damaged(&k))?;
                let t = out_key(graph, &e.src, &e.label, &e.dst);
                (e, t)
            };
            // a self-loop shows up in both scans: count it from the first
            if !out && e.src == e.dst {
                continue;
            }
            c.edges += 1;
            c.body += 16 + k.len() + twin.len();
            if c.body <= crate::record::MAX_BATCH_BODY {
                c.dead.insert(k);
                c.dead.insert(twin);
            }
        }
        Ok(())
    }

    /// Removes a node and every edge into or out of it, in one atomic
    /// write; `false` if there was no such node. A node with more edges
    /// than one write holds (16 MiB of keys, about 100,000 edges with short
    /// ids) is refused with [`GraphError::TooLarge`] and left whole.
    ///
    /// Deletes leave tombstones until compaction, so removing a hub node
    /// slows prefix scans over its old edges until then.
    pub fn graph_remove_node(&self, graph: &str, id: &str) -> GraphResult<bool> {
        check_graph(graph)?;
        check_id(id)?;
        let _g = self.graph_locks().one(graph, id);
        let nk = node_key(graph, id);
        if self.get_system(&nk)?.is_none() {
            return Ok(false);
        }
        // Holding this node's stripe keeps its edge set still: adding or
        // removing an edge locks both ends. Each scan ends before the next
        // engine call (a scan holds the tree's read lock). Keys stop being
        // kept once the batch would pass the limit, so a refused hub costs
        // a count, not its whole edge list in memory.
        let mut c = Cascade {
            dead: BTreeSet::new(),
            edges: 0,
            // the log size of the batch: each delete is 8 bytes plus its key
            body: 8 + nk.len(),
        };
        self.collect(graph, id, true, &mut c)?;
        self.collect(graph, id, false, &mut c)?;
        if c.body > crate::record::MAX_BATCH_BODY {
            return Err(GraphError::TooLarge(c.edges));
        }
        let mut batch = WriteBatch::new();
        for k in &c.dead {
            batch.delete(k);
        }
        batch.delete(&nk);
        self.write_system(batch)
            .map_err(|e| batch_error(e, c.edges))?;
        Ok(true)
    }

    /// Every graph's name, in order.
    pub fn graphs(&self) -> GraphResult<Vec<String>> {
        Ok(self
            .keys_in(GRAPH)?
            .into_iter()
            .map(|k| k[GRAPH.len()..].to_string())
            .collect())
    }

    /// Checks a graph's invariants and returns what's wrong, empty when
    /// it's sound: every edge has both its keys, and both its nodes exist.
    /// It loads every key of the graph, so it's for tests and repair, not
    /// for serving traffic.
    pub fn graph_check(&self, graph: &str) -> GraphResult<Vec<String>> {
        check_graph(graph)?;
        let mut problems = Vec::new();
        let mut nodes = BTreeSet::new();
        for k in self.keys_in(&format!("{NODE}{graph}\0"))? {
            match parse_node(graph, &k) {
                Some(id) => {
                    nodes.insert(id.to_string());
                }
                None => problems.push(format!("bad node key {k:?}")),
            }
        }
        let mut edges = |tag: &str, parse: fn(&str, &str) -> Option<Edge>| {
            let mut set = BTreeSet::new();
            for k in self.keys_in(&format!("{tag}{graph}\0"))? {
                match parse(graph, &k) {
                    Some(e) => {
                        set.insert(e);
                    }
                    None => problems.push(format!("bad edge key {k:?}")),
                }
            }
            Ok::<_, GraphError>(set)
        };
        let outs = edges(OUT, parse_out)?;
        let ins = edges(IN, parse_in)?;
        for e in outs.difference(&ins) {
            problems.push(format!("half edge, no incoming key: {e:?}"));
        }
        for e in ins.difference(&outs) {
            problems.push(format!("half edge, no outgoing key: {e:?}"));
        }
        for e in outs.union(&ins) {
            for id in [&e.src, &e.dst] {
                if !nodes.contains(id) {
                    problems.push(format!("edge {e:?} names missing node {id:?}"));
                }
            }
        }
        Ok(problems)
    }
}

// ---- neighbours (#98) ----

/// Which way to follow edges from a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    /// Edges from the node, keyed by its outgoing keys.
    Out,
    /// Edges into the node, keyed by its incoming keys.
    In,
}

/// One edge seen from a node: its label, the node at the other end, and,
/// for an outgoing edge, its properties. Incoming rows carry `None`: an
/// edge's properties live on its outgoing key, so reading them costs a
/// point read; ask [`Engine::graph_edge`] for them.
#[derive(Clone, Debug, PartialEq)]
pub struct Neighbour {
    pub label: String,
    pub id: String,
    pub props: Option<Value>,
}

/// Rows per page fetched by [`Neighbours`].
pub const PAGE_ROWS: usize = 256;
/// Key and value bytes per page fetched by [`Neighbours`], past which a
/// page ends early (it always holds at least one row).
pub const PAGE_BYTES: usize = 1024 * 1024;

/// A node's neighbours in (label, id) order, fetched a page at a time.
///
/// It holds no lock between pages, so writers are never blocked while it's
/// alive, and it never holds more than one page in memory. It isn't a
/// snapshot: an edge added or removed behind the cursor isn't seen, one
/// ahead of it is.
pub struct Neighbours<'a> {
    db: &'a Engine,
    graph: String,
    id: String,
    dir: Dir,
    label: Option<String>,
    page: VecDeque<Neighbour>,
    cursor: Option<(String, String)>,
    done: bool,
}

impl Iterator for Neighbours<'_> {
    type Item = GraphResult<Neighbour>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.page.is_empty() && !self.done {
            let after = self.cursor.as_ref().map(|(l, i)| (l.as_str(), i.as_str()));
            match self.db.graph_neighbours_page(
                &self.graph,
                &self.id,
                self.dir,
                self.label.as_deref(),
                after,
                PAGE_ROWS,
                PAGE_BYTES,
            ) {
                Ok(rows) => {
                    match rows.last() {
                        Some(n) => self.cursor = Some((n.label.clone(), n.id.clone())),
                        None => self.done = true,
                    }
                    self.page = rows.into();
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
        self.page.pop_front().map(Ok)
    }
}

impl Engine {
    /// An edge's properties, or `None` if there's no such edge.
    pub fn graph_edge(
        &self,
        graph: &str,
        src: &str,
        label: &str,
        dst: &str,
    ) -> GraphResult<Option<Value>> {
        check_graph(graph)?;
        check_id(src)?;
        check_label(label)?;
        check_id(dst)?;
        self.get_system(&out_key(graph, src, label, dst))?
            .map(|t| load(&t))
            .transpose()
    }

    /// A node's neighbours in `dir`, only over edges labelled `label` if
    /// given, in (label, id) order. A missing node has none. See
    /// [`Neighbours`] for what a concurrent write does to it.
    ///
    /// ```no_run
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use youdaheDB::graph::Dir;
    /// let db = youdaheDB::Engine::open("data")?;
    /// for n in db.graph_neighbours("social", "ada", Dir::Out, Some("FOLLOWS"))? {
    ///     println!("ada follows {}", n?.id);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn graph_neighbours(
        &self,
        graph: &str,
        id: &str,
        dir: Dir,
        label: Option<&str>,
    ) -> GraphResult<Neighbours<'_>> {
        check_graph(graph)?;
        check_id(id)?;
        if let Some(l) = label {
            check_label(l)?;
        }
        Ok(Neighbours {
            db: self,
            graph: graph.to_string(),
            id: id.to_string(),
            dir,
            label: label.map(str::to_string),
            page: VecDeque::new(),
            cursor: None,
            done: false,
        })
    }

    /// One page of [`Engine::graph_neighbours`]: the rows strictly after
    /// the `(label, id)` cursor `after`, at most `limit` of them (0 counts
    /// as 1). A row that would take the page past `max_bytes`, counting
    /// each as [`row_bytes`], is left for the next page, except that a page
    /// always holds at least one row if any remain; empty means done. With
    /// a label filter, the cursor's label must be that label.
    #[allow(clippy::too_many_arguments)]
    pub fn graph_neighbours_page(
        &self,
        graph: &str,
        id: &str,
        dir: Dir,
        label: Option<&str>,
        after: Option<(&str, &str)>,
        limit: usize,
        max_bytes: usize,
    ) -> GraphResult<Vec<Neighbour>> {
        let (rows, _, _) =
            self.graph_neighbour_rows(graph, id, dir, label, after, limit, max_bytes)?;
        rows.into_iter()
            .map(|(label, id, text)| {
                let props = match dir {
                    Dir::Out => Some(load(&text)?),
                    Dir::In => None,
                };
                Ok(Neighbour { label, id, props })
            })
            .collect()
    }

    /// [`Engine::graph_neighbours_page`] as stored: (label, id, properties
    /// JSON, empty for `In`), the page's size in [`row_bytes`], and whether
    /// another row exists after it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn graph_neighbour_rows(
        &self,
        graph: &str,
        id: &str,
        dir: Dir,
        label: Option<&str>,
        after: Option<(&str, &str)>,
        limit: usize,
        max_bytes: usize,
    ) -> GraphResult<RawPage<(String, String, String)>> {
        check_graph(graph)?;
        check_id(id)?;
        if let Some(l) = label {
            check_label(l)?;
        }
        let base = match dir {
            Dir::Out => out_prefix(graph, id),
            Dir::In => in_prefix(graph, id),
        };
        let prefix = match label {
            Some(l) => format!("{base}{l}\0"),
            None => base.clone(),
        };
        let start = match after {
            None => prefix.clone(),
            Some((l, other)) => {
                check_label(l)?;
                check_id(other)?;
                if label.is_some_and(|f| f != l) {
                    return Err(GraphError::Invalid(format!(
                        "the cursor's label {l:?} isn't the filter's {:?}",
                        label.unwrap_or_default()
                    )));
                }
                // the first key strictly after the cursor's: neither part
                // holds NUL, so `<label>\0<id>\0` sorts after `<label>\0<id>`
                // and before every other key
                format!("{base}{l}\0{other}\0")
            }
        };
        debug_assert!(start.starts_with(&prefix));
        let end = prefix_end(&prefix);
        let scan = self.scan_range_system(Some(&start), Some(&end))?;
        let mut rows = Vec::new();
        let mut bytes = 0usize;
        let mut more = false;
        for row in scan.iter()? {
            let (k, v) = row?;
            let e = match dir {
                Dir::Out => parse_out(graph, &k),
                Dir::In => parse_in(graph, &k),
            }
            .ok_or_else(|| damaged(&k))?;
            let other = if dir == Dir::Out { e.dst } else { e.src };
            // the parts came off disk: a bad one is damage, not bad input
            if check_label(&e.label).is_err() || check_id(&other).is_err() {
                return Err(damaged(&k));
            }
            let size = row_bytes(&e.label, &other, &v);
            // a row that doesn't fit: there's more
            if rows.len() >= limit.max(1) || (!rows.is_empty() && bytes + size > max_bytes) {
                more = true;
                break;
            }
            bytes += size;
            rows.push((e.label, other, v));
        }
        Ok((rows, bytes, more))
    }

    /// Graph names after `after`, in order, at most `limit`.
    pub fn graphs_after(&self, after: Option<&str>, limit: usize) -> GraphResult<Vec<String>> {
        let start = match after {
            Some(a) => {
                check_graph(a)?;
                format!("{GRAPH}{a}\0")
            }
            None => GRAPH.to_string(),
        };
        let end = prefix_end(GRAPH);
        let scan = self.scan_range_system(Some(&start), Some(&end))?;
        let mut out = Vec::new();
        for row in scan.iter()?.take(limit) {
            let (k, _) = row?;
            out.push(k[GRAPH.len()..].to_string());
        }
        Ok(out)
    }

    /// One page of a graph's nodes in id order, after the id `after`: at
    /// most `limit` (0 counts as 1), within `max_bytes` as
    /// [`Engine::graph_neighbours_page`] counts them, with their
    /// properties.
    pub fn graph_nodes_page(
        &self,
        graph: &str,
        after: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> GraphResult<Vec<(String, Value)>> {
        let (rows, _, _) = self.graph_node_rows(graph, after, limit, max_bytes)?;
        rows.into_iter()
            .map(|(id, text)| Ok((id, load(&text)?)))
            .collect()
    }

    /// [`Engine::graph_nodes_page`] as stored: (id, properties JSON), the
    /// page's size, and whether another row exists after it.
    pub(crate) fn graph_node_rows(
        &self,
        graph: &str,
        after: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> GraphResult<RawPage<(String, String)>> {
        check_graph(graph)?;
        let prefix = format!("{NODE}{graph}\0");
        let start = match after {
            Some(a) => {
                check_id(a)?;
                format!("{prefix}{a}\0")
            }
            None => prefix.clone(),
        };
        let end = prefix_end(&prefix);
        let scan = self.scan_range_system(Some(&start), Some(&end))?;
        let mut rows = Vec::new();
        let mut bytes = 0usize;
        let mut more = false;
        for row in scan.iter()? {
            let (k, v) = row?;
            let id = parse_node(graph, &k).ok_or_else(|| damaged(&k))?;
            let size = id.len() + v.len() + ROW_OVERHEAD;
            if rows.len() >= limit.max(1) || (!rows.is_empty() && bytes + size > max_bytes) {
                more = true;
                break;
            }
            bytes += size;
            rows.push((id.to_string(), v));
        }
        Ok((rows, bytes, more))
    }
}

/// Bytes a row counts for in a page's budget: its label, a separator, the
/// other node's id and the properties, plus the two lengths a ROWS frame
/// adds. The server sends a neighbour row as (`<label>\0<id>`, properties),
/// so this is its size on the wire.
pub fn row_bytes(label: &str, id: &str, props: &str) -> usize {
    label.len() + 1 + id.len() + props.len() + ROW_OVERHEAD
}

/// A page as stored: its rows, their size as [`row_bytes`] counts it, and
/// whether another row exists after them.
pub(crate) type RawPage<T> = (Vec<T>, usize, bool);

// what a ROWS frame adds per row: two u32 lengths (wire::ROW_OVERHEAD)
const ROW_OVERHEAD: usize = 8;

// a node removal being gathered
struct Cascade {
    dead: BTreeSet<String>,
    edges: usize,
    body: usize,
}

fn damaged(key: &str) -> GraphError {
    GraphError::Io(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("a stored graph key doesn't parse: {key:?}"),
    ))
}

pub mod traverse;

#[cfg(test)]
mod tests;
