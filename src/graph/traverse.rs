//! Multi-hop traversals (#99): k-hop pattern matches and breadth-first
//! walks from one start node, with a direction and label filter per hop,
//! an end-node property filter, and hard limits on work, results and time.
//!
//! What comes back is one *witness* path per result node: the first path
//! the walk found to it, which is a shortest one. It isn't every path.
//! Results come out in discovery order: level by level, and within a
//! level, each parent's edges in (label, id) key order.
//!
//! Consistency: the walk reads edges a page at a time, and each page takes
//! and drops the tree's read lock, so writers are never blocked by it. The
//! price is that a writer can add or remove edges between pages: a walk may
//! miss an edge added while it runs, or follow an edge whose far node was
//! removed (such a node is skipped when the property filter needs its
//! properties). Point-in-time traversals wait on MVCC snapshots (#37).
//!
//! Cost: every edge row read counts as one visit, and so does each
//! property read the filter makes. Rows are fetched no further than the
//! visit budget allows. One cost the budget can't see: after a node with
//! many edges is removed, a scan over its range still walks the deleted
//! keys' tombstones until compaction drops them.

use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::Duration;

use super::{
    check_graph, check_id, check_label, Dir, GraphError, GraphResult, PAGE_BYTES, PAGE_ROWS,
};
use crate::engine::Engine;
use crate::env::EnvRef;
use crate::json::Value;

/// The most hops one traversal may take.
pub const MAX_HOPS: usize = 16;
/// The largest visit budget a traversal may ask for.
pub const MAX_VISITS: usize = 1_000_000;
/// The most results a traversal may ask for.
pub const MAX_RESULTS: usize = 100_000;
/// The longest a traversal may ask to run.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(60);
/// The most path bytes (ids and labels) a traversal may ask to return.
pub const MAX_RESULT_BYTES: usize = 16 << 20;

/// Which edges one hop follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Out,
    In,
    /// Outgoing, then incoming: for relations read both ways, like "knows".
    Both,
}

/// One hop: which way, and optionally only edges with this label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hop {
    pub way: Way,
    pub label: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Pattern matches: nodes at the end of exactly `hops.len()` hops, each
    /// hop matching its own [`Hop`]. A node can match at several depths
    /// along the way; each depth keeps its own copy, so a shortcut to a node
    /// at hop 1 doesn't hide the full pattern reaching it at hop 2.
    KHop,
    /// A breadth-first walk: every node reached at depth 1 to `hops.len()`,
    /// each once, at its shortest depth. Hop `d` says how to leave depth `d`.
    Bfs,
}

/// Keep only end nodes whose properties have `field` (top level) equal to
/// `equals`. Nodes along the way aren't filtered.
#[derive(Clone, Debug, PartialEq)]
pub struct PropFilter {
    pub field: String,
    pub equals: Value,
}

/// Per-traversal limits. Reaching one ends the walk with what it found so
/// far and `truncated` set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_visits: usize,
    pub max_results: usize,
    pub timeout: Duration,
    /// Bytes of ids and labels across the returned paths; the path that
    /// would pass it stops the walk as [`Stop::Results`].
    pub max_result_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_visits: 100_000,
            max_results: 1_000,
            timeout: Duration::from_secs(2),
            max_result_bytes: 4 << 20,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Traversal {
    pub start: String,
    pub hops: Vec<Hop>,
    pub mode: Mode,
    pub filter: Option<PropFilter>,
    pub limits: Limits,
}

/// One step of a path: the edge's label and which way it was followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub label: String,
    pub dir: Dir,
}

/// A path from the start: `nodes[i]` to `nodes[i + 1]` is `steps[i]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Path {
    pub nodes: Vec<String>,
    pub steps: Vec<Step>,
}

impl Path {
    pub fn end(&self) -> &str {
        self.nodes.last().map(String::as_str).unwrap_or_default()
    }
}

/// What one depth of the walk did: the raw numbers a trace is drawn from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HopStats {
    /// Edge rows read leaving this depth.
    pub rows: usize,
    /// Key and value bytes of those rows.
    pub bytes: usize,
    /// Nodes reached for the first time at the next depth.
    pub new_nodes: usize,
    /// Candidate end nodes the property filter dropped (missing ones too).
    pub filtered: usize,
    pub elapsed: Duration,
}

/// Why a walk stopped early.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Visits,
    /// `max_results` or `max_result_bytes`.
    Results,
    Timeout,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Traversed {
    pub paths: Vec<Path>,
    /// One entry per depth the walk ran, from the start's.
    pub hops: Vec<HopStats>,
    pub visits: usize,
    pub truncated: bool,
    pub reason: Option<Stop>,
    /// The depth (0 is leaving the start) that was running when it stopped.
    pub stopped_at: Option<usize>,
}

/// A node the walk reached: its id, and how it got there. Ids are shared
/// with the dedup sets, so each is held once however often it's seen.
struct Seen {
    id: Rc<str>,
    // (entry it came from, edge label, direction followed)
    from: Option<(usize, String, Dir)>,
}

struct Walk<'a> {
    db: &'a Engine,
    graph: &'a str,
    t: &'a Traversal,
    env: EnvRef,
    deadline: Duration,
    seen: Vec<Seen>,
    out: Traversed,
    result_bytes: usize,
}

/// Why `run` returned early: a limit, or the engine failed.
enum Halt {
    Stop(Stop),
    Fail(GraphError),
}

impl From<GraphError> for Halt {
    fn from(e: GraphError) -> Self {
        Halt::Fail(e)
    }
}

impl Engine {
    /// Runs `t` over `graph`. See the module docs for what it returns.
    pub fn graph_traverse(&self, graph: &str, t: &Traversal) -> GraphResult<Traversed> {
        check(graph, t)?;
        let env = self.env().clone();
        let started = env.now();
        if self.graph_node(graph, &t.start)?.is_none() {
            return Err(GraphError::NotFound(t.start.clone()));
        }
        let mut w = Walk {
            db: self,
            graph,
            t,
            deadline: started + t.limits.timeout,
            env,
            seen: vec![Seen {
                id: Rc::from(t.start.as_str()),
                from: None,
            }],
            result_bytes: 0,
            out: Traversed {
                paths: Vec::new(),
                hops: Vec::new(),
                visits: 0,
                truncated: false,
                reason: None,
                stopped_at: None,
            },
        };
        match w.run() {
            Ok(()) => {}
            Err(Halt::Stop(why)) => {
                w.out.truncated = true;
                w.out.reason = Some(why);
                w.out.stopped_at = Some(w.out.hops.len().saturating_sub(1));
            }
            Err(Halt::Fail(e)) => return Err(e),
        }
        Ok(w.out)
    }
}

fn check(graph: &str, t: &Traversal) -> GraphResult<()> {
    check_graph(graph)?;
    check_id(&t.start)?;
    if t.hops.is_empty() || t.hops.len() > MAX_HOPS {
        return Err(GraphError::Invalid(format!(
            "a traversal takes 1 to {MAX_HOPS} hops, not {}",
            t.hops.len()
        )));
    }
    for h in &t.hops {
        if let Some(l) = &h.label {
            check_label(l)?;
        }
    }
    let l = &t.limits;
    if !(1..=MAX_VISITS).contains(&l.max_visits) {
        return Err(GraphError::Invalid(format!(
            "max_visits must be 1 to {MAX_VISITS}"
        )));
    }
    if !(1..=MAX_RESULT_BYTES).contains(&l.max_result_bytes) {
        return Err(GraphError::Invalid(format!(
            "max_result_bytes must be 1 to {MAX_RESULT_BYTES}"
        )));
    }
    if !(1..=MAX_RESULTS).contains(&l.max_results) {
        return Err(GraphError::Invalid(format!(
            "max_results must be 1 to {MAX_RESULTS}"
        )));
    }
    if l.timeout.is_zero() || l.timeout > MAX_TIMEOUT {
        return Err(GraphError::Invalid(format!(
            "the timeout must be above 0 and at most {}s",
            MAX_TIMEOUT.as_secs()
        )));
    }
    if let Some(f) = &t.filter {
        if f.field.is_empty() {
            return Err(GraphError::Invalid("the filter needs a field".into()));
        }
    }
    Ok(())
}

impl Walk<'_> {
    fn run(&mut self) -> Result<(), Halt> {
        let last = self.t.hops.len() - 1;
        let bfs = self.t.mode == Mode::Bfs;
        // Bfs: every node once over the whole walk. KHop: once per depth.
        let mut everywhere: BTreeSet<Rc<str>> = BTreeSet::new();
        if bfs {
            everywhere.insert(self.seen[0].id.clone());
        }
        let mut frontier = vec![0usize];
        for (depth, hop) in self.t.hops.iter().enumerate() {
            self.out.hops.push(HopStats::default());
            let began = self.env.now();
            let mut here: BTreeSet<Rc<str>> = BTreeSet::new();
            let mut next = Vec::new();
            let emit = bfs || depth == last;
            let r = (|| {
                for &at in &frontier {
                    let dirs: &[Dir] = match hop.way {
                        Way::Out => &[Dir::Out],
                        Way::In => &[Dir::In],
                        Way::Both => &[Dir::Out, Dir::In],
                    };
                    for &dir in dirs {
                        let mut after: Option<(String, String)> = None;
                        loop {
                            self.time()?;
                            let room = self.t.limits.max_visits - self.out.visits;
                            if room == 0 {
                                return Err(Halt::Stop(Stop::Visits));
                            }
                            let id = self.seen[at].id.clone();
                            let (rows, bytes, more) = self.db.graph_neighbour_rows(
                                self.graph,
                                &id,
                                dir,
                                hop.label.as_deref(),
                                after.as_ref().map(|(l, o)| (l.as_str(), o.as_str())),
                                room.min(PAGE_ROWS),
                                PAGE_BYTES,
                            )?;
                            let stats = self.out.hops.last_mut().expect("pushed above");
                            stats.rows += rows.len();
                            stats.bytes += bytes;
                            self.out.visits += rows.len();
                            for (label, other, _) in &rows {
                                let fresh = {
                                    let set = if bfs { &mut everywhere } else { &mut here };
                                    if set.contains(other.as_str()) {
                                        None
                                    } else {
                                        let id: Rc<str> = Rc::from(other.as_str());
                                        set.insert(id.clone());
                                        Some(id)
                                    }
                                };
                                let Some(other) = fresh else {
                                    continue;
                                };
                                self.out.hops.last_mut().expect("pushed above").new_nodes += 1;
                                let idx = self.seen.len();
                                self.seen.push(Seen {
                                    id: other,
                                    from: Some((at, label.clone(), dir)),
                                });
                                next.push(idx);
                                if emit {
                                    self.consider(idx)?;
                                }
                            }
                            match (more, rows.last()) {
                                (true, Some((l, o, _))) => after = Some((l.clone(), o.clone())),
                                _ => break,
                            }
                        }
                    }
                }
                Ok(())
            })();
            self.out.hops.last_mut().expect("pushed above").elapsed =
                self.env.now().saturating_sub(began);
            r?;
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
        Ok(())
    }

    fn time(&self) -> Result<(), Halt> {
        if self.env.now() >= self.deadline {
            Err(Halt::Stop(Stop::Timeout))
        } else {
            Ok(())
        }
    }

    /// Adds entry `idx` as a result if it passes the filter. Stops on the
    /// first match past `max_results`, so exactly `max_results` matches
    /// isn't reported as truncated.
    fn consider(&mut self, idx: usize) -> Result<(), Halt> {
        // a page can bring up to PAGE_ROWS filter reads
        self.time()?;
        if let Some(f) = &self.t.filter {
            if self.out.visits >= self.t.limits.max_visits {
                return Err(Halt::Stop(Stop::Visits));
            }
            self.out.visits += 1;
            let id = self.seen[idx].id.clone();
            // removed while we walked: not a match
            let keep = self
                .db
                .graph_node(self.graph, &id)?
                .is_some_and(|props| props.get(&f.field) == Some(&f.equals));
            if !keep {
                self.out
                    .hops
                    .last_mut()
                    .expect("a depth is running")
                    .filtered += 1;
                return Ok(());
            }
        }
        if self.out.paths.len() == self.t.limits.max_results {
            return Err(Halt::Stop(Stop::Results));
        }
        let path = self.path(idx);
        let size: usize = path.nodes.iter().map(String::len).sum::<usize>()
            + path.steps.iter().map(|s| s.label.len() + 1).sum::<usize>();
        if self.result_bytes + size > self.t.limits.max_result_bytes {
            return Err(Halt::Stop(Stop::Results));
        }
        self.result_bytes += size;
        self.out.paths.push(path);
        Ok(())
    }

    fn path(&self, mut idx: usize) -> Path {
        let mut nodes = vec![self.seen[idx].id.to_string()];
        let mut steps = Vec::new();
        while let Some((from, label, dir)) = &self.seen[idx].from {
            steps.push(Step {
                label: label.clone(),
                dir: *dir,
            });
            nodes.push(self.seen[*from].id.to_string());
            idx = *from;
        }
        nodes.reverse();
        steps.reverse();
        Path { nodes, steps }
    }
}

#[cfg(test)]
mod qa_tests;
#[cfg(test)]
mod tests;
