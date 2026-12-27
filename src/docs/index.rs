//! Secondary indexes and find-by-field (#128).
//!
//! - definition: `\0x\0<coll>\0<gen>` → `{"path":..,"state":..,"reason":..}`
//! - backfill cursor: `\0x\0<coll>\0<gen>\0after` → the last id indexed
//! - entry: `\0i\0<coll>\0<gen>\0<enc(value)><id>` → `""`
//! - generation high-water mark: `\0xg\0<coll>` → the highest allocated gen
//!
//! `gen` (16 hex digits) is new for every index, so a dropped index's
//! entries, still being cleaned up, never mix with a new index on the same
//! path. Entries are written in the same batch as their document.
//!
//! Locks, in order: document stripes (ascending when more than one), the
//! registry lock, the large-batch lock, the definitions mutex, then the engine's own. No scan is
//! held while taking a lock or writing: keys are collected first.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, MutexGuard};

use super::enc::{self, after_all, enc, type_range};
use super::{check_collection, coll_key, doc_key, load, lock, DocError, DocResult, Locks, STRIPES};
use crate::engine::{Engine, WriteBatch};
use crate::env::EnvRef;
use crate::json::{self, Limits, Value};
use crate::log::log_warn;

/// Most indexes on one collection.
pub const MAX_INDEXES: usize = 16;
/// Most index entries one document may have, over all its indexes.
pub const MAX_ENTRIES_PER_DOC: usize = 2_000;
/// Most dotted segments in an index path.
pub const MAX_PATH_SEGMENTS: usize = 8;
/// Longest segment of an index path.
pub const MAX_SEGMENT_LEN: usize = 64;
/// Most index entries one find request reads.
pub const FIND_MAX_ENTRIES: usize = 4_096;
/// What a find counts per row on top of its id and text (the wire's row
/// overhead).
pub const FIND_ROW_OVERHEAD: usize = 8;
/// Most bytes of index keys one find request reads.
pub const FIND_MAX_KEY_BYTES: usize = 4 * 1024 * 1024;
/// Longest `after` cursor a find accepts.
pub const MAX_CURSOR_LEN: usize = 4_096;

// backfill: documents per committed chunk, and their bytes
const CHUNK_DOCS: usize = 32;
const CHUNK_BYTES: usize = 1024 * 1024;
// backfill: index entry bytes per committed batch (the log takes 16 MiB;
// one document's entries are at most ~3.5 MiB)
const CHUNK_ENTRY_BYTES: usize = 8 * 1024 * 1024;
// drop: entries deleted per batch
const DROP_BATCH: usize = 1_000;

const DEF: &str = "\0x\0";
const ENTRY: &str = "\0i\0";
const GEN: &str = "\0xg\0";

/// Where an index is in its life.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexState {
    /// Backfilling existing documents; writes keep it current meanwhile.
    Building,
    /// Complete: finds use it.
    Ready,
    /// The build stopped (the reason says why); drop it and fix the data.
    Failed(String),
    /// Being deleted in the background.
    Dropping,
}

impl IndexState {
    fn name(&self) -> &'static str {
        match self {
            IndexState::Building => "building",
            IndexState::Ready => "ready",
            IndexState::Failed(_) => "failed",
            IndexState::Dropping => "dropping",
        }
    }
    // writes keep these current
    fn maintained(&self) -> bool {
        matches!(self, IndexState::Building | IndexState::Ready)
    }
}

/// An index on one collection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDef {
    pub path: String,
    pub gen: u64,
    pub state: IndexState,
}

impl IndexDef {
    fn to_json(&self) -> String {
        let mut m = vec![
            ("path".to_string(), Value::String(self.path.clone())),
            ("state".to_string(), Value::String(self.state.name().into())),
        ];
        if let IndexState::Failed(r) = &self.state {
            m.push(("reason".to_string(), Value::String(r.clone())));
        }
        Value::Object(m).to_json()
    }

    fn from_json(gen: u64, text: &str) -> io::Result<IndexDef> {
        let bad = |what: &str| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("index definition {gen:016x}: {what}"),
            )
        };
        let v = json::parse(text, Limits::default()).map_err(|e| bad(&e.to_string()))?;
        let s = |k: &str| match v.get(k) {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        };
        let path = s("path").ok_or_else(|| bad("no path"))?;
        let state = match s("state").as_deref() {
            Some("building") => IndexState::Building,
            Some("ready") => IndexState::Ready,
            Some("failed") => IndexState::Failed(s("reason").unwrap_or_default()),
            Some("dropping") => IndexState::Dropping,
            _ => return Err(bad("bad state")),
        };
        Ok(IndexDef { path, gen, state })
    }
}

/// Index definitions and the jobs thread's mailbox, kept in [`Locks`].
#[derive(Default)]
pub(crate) struct Indexes {
    // every collection's definitions; replaced whole, never edited in place
    defs: std::sync::Mutex<BTreeMap<String, Arc<Vec<IndexDef>>>>,
    generations: std::sync::Mutex<BTreeMap<String, u64>>,
    jobs: std::sync::Mutex<Jobs>,
    wake: std::sync::Condvar,
}

#[derive(Default)]
struct Jobs {
    stop: bool,
    pending: bool,
}

impl Locks {
    pub(crate) fn stop_jobs(&self) {
        lock(&self.indexes.jobs).stop = true;
        self.indexes.wake.notify_all();
    }

    fn wake_jobs(&self) {
        lock(&self.indexes.jobs).pending = true;
        self.indexes.wake.notify_all();
    }

    fn defs(&self) -> MutexGuard<'_, BTreeMap<String, Arc<Vec<IndexDef>>>> {
        lock(&self.indexes.defs)
    }

    // a snapshot of one collection's definitions
    fn defs_of(&self, coll: &str) -> Arc<Vec<IndexDef>> {
        self.defs().get(coll).cloned().unwrap_or_default()
    }

    // every stripe, ascending: no document write is in flight while held
    pub(crate) fn all_stripes(&self) -> Vec<MutexGuard<'_, ()>> {
        (0..STRIPES).map(|i| self.stripe_at(i)).collect()
    }
}

/// Checks an index path and splits it into segments.
pub fn check_path(path: &str) -> DocResult<Vec<&str>> {
    let segs: Vec<&str> = path.split('.').collect();
    let ok = segs.len() <= MAX_PATH_SEGMENTS
        && segs.iter().all(|s| {
            !s.is_empty()
                && s.len() <= MAX_SEGMENT_LEN
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        });
    if !ok {
        return Err(DocError::Invalid(format!(
            "index path {path:?}: use up to {MAX_PATH_SEGMENTS} dot-separated names of \
             1 to {MAX_SEGMENT_LEN} letters, digits, '_' or '-'"
        )));
    }
    Ok(segs)
}

/// The scalars a document holds at `segs`: the value itself, or the
/// scalar elements of an array there. Objects and missing paths: none.
pub fn values_at<'v>(doc: &'v Value, segs: &[&str]) -> Vec<&'v Value> {
    let mut v = doc;
    for s in segs {
        match v.get(s) {
            Some(next) => v = next,
            None => return Vec::new(),
        }
    }
    match v {
        Value::Object(_) => Vec::new(),
        Value::Array(items) => items
            .iter()
            .filter(|i| !matches!(i, Value::Array(_) | Value::Object(_)))
            .collect(),
        scalar => vec![scalar],
    }
}

fn def_key(coll: &str, gen: u64) -> String {
    format!("{DEF}{coll}\0{gen:016x}")
}

fn cursor_key(coll: &str, gen: u64) -> String {
    format!("{DEF}{coll}\0{gen:016x}\0after")
}

fn generation_key(coll: &str) -> String {
    format!("{GEN}{coll}")
}

fn entry_prefix(coll: &str, gen: u64) -> String {
    format!("{ENTRY}{coll}\0{gen:016x}\0")
}

// the end of a prefix ending in NUL: the same with \u{1}
fn prefix_end(prefix: &str) -> String {
    format!("{}\u{1}", &prefix[..prefix.len() - 1])
}

// a document's entry keys for one index
fn entries(coll: &str, id: &str, def: &IndexDef, doc: &Value) -> BTreeSet<String> {
    let segs: Vec<&str> = def.path.split('.').collect();
    let prefix = entry_prefix(coll, def.gen);
    values_at(doc, &segs)
        .into_iter()
        .filter_map(enc)
        .map(|(e, _)| format!("{prefix}{e}{id}"))
        .collect()
}

/// Splits an entry's suffix (after the index prefix) into its encoded value
/// and the document id. Encodings are self-delimiting.
fn split_entry(rest: &str) -> Option<(&str, &str)> {
    let b = rest.as_bytes();
    let end = match *b.first()? {
        b'a' | b'b' | b'c' => 1,
        b'd' => match *b.get(1)? {
            b'2' => 2,
            b'1' => 2 + 16 + rest.get(18..)?.find(['~', '}'])? + 1,
            b'3' => 2 + 16 + rest.get(18..)?.find(['\0', '\u{1}'])? + 1,
            _ => return None,
        },
        b'e' => {
            let mut i = 1;
            loop {
                match *b.get(i)? {
                    0 => break i + 1,
                    1 => match *b.get(i + 1)? {
                        1 | 2 => i += 2,
                        3 => break i + 2,
                        _ => return None,
                    },
                    _ => i += 1,
                }
            }
        }
        _ => return None,
    };
    Some((rest.get(..end)?, rest.get(end..)?))
}

/// A find condition on an indexed field.
#[derive(Clone, Debug, PartialEq)]
pub enum Cond {
    /// Equal to a scalar.
    Eq(Value),
    /// Within bounds, each `(value, inclusive)`. A one-sided range stays
    /// within its bound's JSON type; two bounds must share a type.
    Range {
        lower: Option<(Value, bool)>,
        upper: Option<(Value, bool)>,
    },
}

// JSON type order, as enc's tags
fn tag(v: &Value) -> DocResult<char> {
    enc(v).and_then(|(e, _)| enc::type_of(&e)).ok_or_else(|| {
        DocError::Invalid("find values must be null, booleans, numbers or strings".into())
    })
}

fn json_cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.cmp(y),
        (Value::String(x), Value::String(y)) => x.cmp(y),
        _ => {
            let (ea, eb) = (enc(a).map(|e| e.0), enc(b).map(|e| e.0));
            ea.cmp(&eb)
        }
    }
}

impl Cond {
    fn check(&self) -> DocResult<()> {
        match self {
            Cond::Eq(v) => tag(v).map(|_| ()),
            Cond::Range { lower, upper } => {
                let (l, u) = (
                    lower.as_ref().map(|(v, _)| tag(v)).transpose()?,
                    upper.as_ref().map(|(v, _)| tag(v)).transpose()?,
                );
                match (l, u) {
                    (None, None) => Err(DocError::Invalid("a range needs a bound".into())),
                    (Some(a), Some(b)) if a != b => Err(DocError::Invalid(
                        "a range's bounds must be the same JSON type".into(),
                    )),
                    _ => Ok(()),
                }
            }
        }
    }

    /// Whether a value matches, by JSON order and type bracketing.
    pub fn matches(&self, v: &Value) -> bool {
        use std::cmp::Ordering::*;
        match self {
            Cond::Eq(x) => tag(x).ok() == tag(v).ok() && json_cmp(v, x) == Equal,
            Cond::Range { lower, upper } => {
                let t = lower
                    .as_ref()
                    .or(upper.as_ref())
                    .and_then(|(b, _)| tag(b).ok());
                if tag(v).ok() != t {
                    return false;
                }
                let lo = lower.as_ref().is_none_or(|(b, inc)| match json_cmp(v, b) {
                    Greater => true,
                    Equal => *inc,
                    Less => false,
                });
                let hi = upper.as_ref().is_none_or(|(b, inc)| match json_cmp(v, b) {
                    Less => true,
                    Equal => *inc,
                    Greater => false,
                });
                lo && hi
            }
        }
    }

    // [start, end) over entry suffixes, widened where an encoding was cut
    fn suffix_range(&self) -> (String, String) {
        let (lower, upper) = match self {
            Cond::Eq(v) => (Some((v.clone(), true)), Some((v.clone(), true))),
            Cond::Range { lower, upper } => (lower.clone(), upper.clone()),
        };
        let t = lower
            .as_ref()
            .or(upper.as_ref())
            .and_then(|(v, _)| tag(v).ok())
            .expect("checked");
        let (type_start, type_end) = type_range(t);
        let start = match &lower {
            None => type_start,
            Some((v, inc)) => {
                let (e, cut) = enc(v).expect("scalar");
                if *inc || cut {
                    e
                } else {
                    after_all(&e)
                }
            }
        };
        let end = match &upper {
            None => type_end,
            Some((v, inc)) => {
                let (e, cut) = enc(v).expect("scalar");
                if *inc || cut {
                    after_all(&e)
                } else {
                    e
                }
            }
        };
        (start, end)
    }
}

/// One page of a find.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindPage {
    /// (id, document as stored)
    pub rows: Vec<(String, String)>,
    /// Pass as `after` for the next page; `None` when the range is done.
    pub next: Option<String>,
}

impl Engine {
    // Loads every definition and starts the jobs thread (at open).
    pub(crate) fn start_index_jobs(&self, env: &EnvRef) -> io::Result<()> {
        let mut all: BTreeMap<String, Vec<IndexDef>> = BTreeMap::new();
        let scan = self.scan_range_system(Some(DEF), Some("\0x\u{1}"))?;
        let rows: Vec<(String, String)> = scan.iter()?.collect::<io::Result<_>>()?;
        drop(scan);
        let mut work = false;
        for (k, v) in rows {
            let rest = &k[DEF.len()..];
            let Some((coll, gen)) = rest.split_once('\0') else {
                continue;
            };
            if gen.len() != 16 {
                continue; // a cursor key
            }
            let gen = u64::from_str_radix(gen, 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad index key"))?;
            let def = IndexDef::from_json(gen, &v)?;
            work |= matches!(def.state, IndexState::Building | IndexState::Dropping);
            all.entry(coll.to_string()).or_default().push(def);
        }
        let scan = self.scan_range_system(Some(GEN), Some("\0xg\u{1}"))?;
        let rows: Vec<(String, String)> = scan.iter()?.collect::<io::Result<_>>()?;
        drop(scan);
        let mut generations = BTreeMap::new();
        for (key, value) in rows {
            let coll = &key[GEN.len()..];
            check_collection(coll).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("bad index generation key: {e}"),
                )
            })?;
            if value.len() != 16 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "bad index generation value",
                ));
            }
            let gen = u64::from_str_radix(&value, 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad index generation"))?;
            generations.insert(coll.to_string(), gen);
        }
        for (coll, defs) in &all {
            let max = defs.iter().map(|def| def.gen).max().unwrap_or(0);
            generations
                .entry(coll.clone())
                .and_modify(|gen| *gen = (*gen).max(max))
                .or_insert(max);
        }
        *self.doc_locks().defs() = all.into_iter().map(|(c, d)| (c, Arc::new(d))).collect();
        *lock(&self.doc_locks().indexes.generations) = generations;
        let me = self.detached();
        let t = env.spawn("youdahedb-index", Box::new(move || me.jobs_thread()))?;
        self.set_jobs_thread(t);
        if work {
            self.doc_locks().wake_jobs();
        }
        Ok(())
    }

    /// The indexes of a collection, in creation order.
    pub fn indexes(&self, coll: &str) -> DocResult<Vec<IndexDef>> {
        check_collection(coll)?;
        Ok(self.doc_locks().defs_of(coll).to_vec())
    }

    /// Adds an index on `path` and starts filling it in the background.
    /// [`DocError::Conflict`] if one exists.
    pub fn create_index(&self, coll: &str, path: &str) -> DocResult<()> {
        check_collection(coll)?;
        check_path(path)?;
        let locks = self.doc_locks();
        let _stripes = locks.all_stripes();
        let _registry = lock(&locks.registry);
        let mut defs = locks.defs();
        let current = defs.get(coll).cloned().unwrap_or_default();
        let live = current.iter().filter(|d| d.state != IndexState::Dropping);
        if live.clone().any(|d| d.path == path) {
            return Err(DocError::Conflict);
        }
        if live.count() >= MAX_INDEXES {
            return Err(DocError::Invalid(format!(
                "a collection has at most {MAX_INDEXES} indexes"
            )));
        }
        let mut generations = lock(&locks.indexes.generations);
        let last = generations
            .get(coll)
            .copied()
            .unwrap_or(0)
            .max(current.iter().map(|d| d.gen).max().unwrap_or(0));
        let gen = last
            .checked_add(1)
            .ok_or_else(|| DocError::Invalid("index generation space exhausted".into()))?;
        let def = IndexDef {
            path: path.to_string(),
            gen,
            state: IndexState::Building,
        };
        let mut batch = WriteBatch::new();
        batch.put(&generation_key(coll), &format!("{gen:016x}"));
        batch.put(&def_key(coll, gen), &def.to_json());
        batch.put(&coll_key(coll), "{}");
        // Reserve before writing: an I/O error can leave the batch's outcome
        // unknown, and reusing this generation could mix index entries.
        generations.insert(coll.to_string(), gen);
        self.write_system(batch)?;
        let mut next = current.to_vec();
        next.push(def);
        defs.insert(coll.to_string(), Arc::new(next));
        drop(defs);
        locks.wake_jobs();
        Ok(())
    }

    /// Stops using the index on `path` and deletes it in the background.
    /// [`DocError::NotFound`] if there is none.
    pub fn drop_index(&self, coll: &str, path: &str) -> DocResult<()> {
        check_collection(coll)?;
        check_path(path)?;
        let locks = self.doc_locks();
        let _stripes = locks.all_stripes();
        let mut defs = locks.defs();
        let current = defs.get(coll).cloned().unwrap_or_default();
        let Some(i) = current
            .iter()
            .position(|d| d.path == path && d.state != IndexState::Dropping)
        else {
            return Err(DocError::NotFound);
        };
        let mut next = current.to_vec();
        next[i].state = IndexState::Dropping;
        let mut batch = WriteBatch::new();
        batch.put(&def_key(coll, next[i].gen), &next[i].to_json());
        self.write_system(batch)?;
        defs.insert(coll.to_string(), Arc::new(next));
        drop(defs);
        locks.wake_jobs();
        Ok(())
    }

    // The index part of a document write, under its stripe lock: deletes
    // for entries the old document had and the new one doesn't, puts for
    // the reverse. A ready index that would take too many entries refuses
    // the write; a building one fails instead (in the same batch) and is
    // added to `failing`. One already there, failed by an earlier document
    // of the same batch, is no longer maintained.
    pub(super) fn index_changes(
        &self,
        coll: &str,
        id: &str,
        old: Option<&Value>,
        new: Option<&Value>,
        failing: &mut Vec<Failing>,
        batch: &mut WriteBatch,
    ) -> DocResult<()> {
        let defs = self.doc_locks().defs_of(coll);
        let mut total = 0;
        // every building index the write pushes over the cap fails, not
        // just the first: one left building would go ready without it
        let earlier = failing.len();
        let mut order: Vec<&IndexDef> = defs
            .iter()
            .filter(|d| d.state.maintained())
            .filter(|d| !failing.iter().any(|f| f.coll == coll && f.gen == d.gen))
            .collect();
        // ready indexes count first: a building one gives way to them
        order.sort_by_key(|d| d.state != IndexState::Ready);
        for def in order {
            let before = old.map(|d| entries(coll, id, def, d)).unwrap_or_default();
            let mut after = new.map(|d| entries(coll, id, def, d)).unwrap_or_default();
            if total + after.len() > MAX_ENTRIES_PER_DOC {
                let reason = format!(
                    "document {id:?} would have more than {MAX_ENTRIES_PER_DOC} index entries"
                );
                if def.state == IndexState::Ready {
                    return Err(DocError::Invalid(format!(
                        "{reason}; index {:?} needs one per distinct value at its path",
                        def.path
                    )));
                }
                failing.push(Failing {
                    coll: coll.to_string(),
                    gen: def.gen,
                    path: def.path.clone(),
                    reason,
                });
                after.clear();
            }
            total += after.len();
            for k in before.difference(&after) {
                batch.delete(k);
            }
            for k in after.difference(&before) {
                batch.put(k, "");
            }
        }
        for f in &failing[earlier..] {
            if let Some(def) = defs.iter().find(|d| d.gen == f.gen) {
                let failed = IndexDef {
                    state: IndexState::Failed(f.reason.clone()),
                    ..def.clone()
                };
                batch.put(&def_key(coll, f.gen), &failed.to_json());
            }
        }
        Ok(())
    }

    pub(super) fn has_maintained_indexes(&self, coll: &str) -> bool {
        self.doc_locks()
            .defs_of(coll)
            .iter()
            .any(|d| d.state.maintained())
    }

    // Commits a write that fails building indexes, their `failed`
    // definitions in the batch. If one went ready meanwhile, it can't fail
    // any more: the write is refused, like any write a ready index can't
    // take. Disk and cache change together under the definitions lock.
    pub(super) fn commit_failing(&self, failing: Vec<Failing>, batch: WriteBatch) -> DocResult<()> {
        let mut defs = self.doc_locks().defs();
        for f in &failing {
            let state = defs
                .get(&f.coll)
                .and_then(|ds| ds.iter().find(|d| d.gen == f.gen))
                .map(|d| d.state.clone());
            match state {
                Some(IndexState::Building) => {}
                Some(IndexState::Ready) => {
                    return Err(DocError::Invalid(format!(
                        "{}; the index on {:?} needs one per distinct value at its path",
                        f.reason, f.path
                    )))
                }
                // failed or dropping already: the failed definition in the
                // batch would undo that, so it goes without it
                _ => {
                    return Err(DocError::Invalid(
                        "the collection's indexes changed during the write; retry it".into(),
                    ))
                }
            }
        }
        self.write_system(batch).map_err(super::batch_error)?;
        for f in failing {
            set_state_locked(&mut defs, &f.coll, f.gen, IndexState::Failed(f.reason));
        }
        Ok(())
    }
}

impl Engine {
    /// Documents whose value at `path` meets `cond`, in (value, id) order,
    /// via a ready index. At most `limit` rows, and no row that would take
    /// their ids and text (plus 8 bytes each) past `max_bytes`, except a
    /// first one. Each
    /// document is checked against `cond` as read, so a write racing the
    /// find never yields a non-match. A document with several matching
    /// array elements is returned once. Pages are not a snapshot: a
    /// document written between pages may be returned or missed.
    pub fn find(
        &self,
        coll: &str,
        path: &str,
        cond: &Cond,
        after: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> DocResult<FindPage> {
        check_collection(coll)?;
        let segs = check_path(path)?;
        cond.check()?;
        if limit == 0 {
            return Err(DocError::Invalid("find limit must be at least 1".into()));
        }
        if after.is_some_and(|a| a.len() > MAX_CURSOR_LEN) {
            return Err(DocError::Invalid("find cursor too long".into()));
        }
        let defs = self.doc_locks().defs_of(coll);
        let Some(def) = defs
            .iter()
            .find(|d| d.path == path && d.state != IndexState::Dropping)
        else {
            return Err(DocError::NotFound);
        };
        match &def.state {
            IndexState::Ready => {}
            IndexState::Building => return Err(DocError::Building(path.to_string())),
            IndexState::Failed(r) => {
                return Err(DocError::Invalid(format!(
                    "the index on {path:?} failed to build: {r}; drop it and create it again"
                )))
            }
            IndexState::Dropping => unreachable!(),
        }
        let prefix = entry_prefix(coll, def.gen);
        let (lo, hi) = cond.suffix_range();
        let mut start = format!("{prefix}{lo}");
        if let Some(a) = after {
            // the first key strictly after the cursor's entry
            start = start.max(format!("{prefix}{a}\0"));
        }
        let end = format!("{prefix}{hi}");
        if start >= end {
            return Ok(FindPage {
                rows: Vec::new(),
                next: None,
            });
        }
        // the entries first, and the scan dropped, before any read
        let scan = self.scan_range_system(Some(&start), Some(&end))?;
        let mut keys = Vec::new();
        let mut key_bytes = 0;
        let mut exhausted = true;
        for entry in scan.iter()? {
            if keys.len() >= FIND_MAX_ENTRIES || key_bytes >= FIND_MAX_KEY_BYTES {
                exhausted = false;
                break;
            }
            let (k, _) = entry?;
            key_bytes += k.len();
            keys.push(k[prefix.len()..].to_string());
        }
        drop(scan);
        let mut rows = Vec::new();
        let mut bytes = 0usize;
        let mut last = None;
        let mut stopped = false;
        // a document read for an entry it isn't emitted at: its smallest
        // matching value, so its other entries on this page skip the read.
        // At most two reads per document per page, however many entries.
        let mut seen: BTreeMap<&str, Option<String>> = BTreeMap::new();
        for suffix in &keys {
            if rows.len() >= limit {
                stopped = true;
                break;
            }
            let Some((e, id)) = split_entry(suffix) else {
                last = Some(suffix);
                continue;
            };
            if let Some(m) = seen.get(id) {
                if m.as_deref() != Some(e) {
                    last = Some(suffix);
                    continue;
                }
            }
            let Some(text) = self.get_system(&doc_key(coll, id))? else {
                last = Some(suffix);
                continue;
            };
            let doc = load(&text)?;
            // emitted only at its smallest matching value: once per find
            let smallest = values_at(&doc, &segs)
                .into_iter()
                .filter(|v| cond.matches(v))
                .min_by(|a, b| json_cmp(a, b));
            match smallest.and_then(enc) {
                Some((m, _)) if m == e => {}
                m => {
                    seen.insert(id, m.map(|(m, _)| m));
                    last = Some(suffix);
                    continue;
                }
            }
            // like a scan page: never past the budget, except a first row
            let size = id.len() + text.len() + FIND_ROW_OVERHEAD;
            if !rows.is_empty() && bytes + size > max_bytes {
                stopped = true;
                break;
            }
            bytes += size;
            last = Some(suffix);
            rows.push((id.to_string(), text));
        }
        let next = if stopped || !exhausted {
            last.cloned()
        } else {
            None
        };
        Ok(FindPage { rows, next })
    }

    // ---- the jobs thread: backfill and drop ----

    fn jobs_thread(self) {
        let locks = self.doc_locks();
        loop {
            {
                let mut j = lock(&locks.indexes.jobs);
                while !j.pending && !j.stop {
                    j = locks
                        .indexes
                        .wake
                        .wait(j)
                        .unwrap_or_else(|e| e.into_inner());
                }
                if j.stop {
                    return;
                }
                j.pending = false;
            }
            let work: Vec<(String, IndexDef)> = locks
                .defs()
                .iter()
                .flat_map(|(c, ds)| ds.iter().map(move |d| (c.clone(), d.clone())))
                .filter(|(_, d)| matches!(d.state, IndexState::Building | IndexState::Dropping))
                .collect();
            for (coll, def) in work {
                if self.stopping() {
                    return;
                }
                let done = match def.state {
                    IndexState::Building => self.backfill(&coll, &def),
                    _ => self.clean_up(&coll, &def),
                };
                if let Err(e) = done {
                    if def.state == IndexState::Building {
                        self.fail(&coll, def.gen, format!("backfill stopped: {e}"));
                    } else {
                        // tried again on the next wake or open
                        log_warn!(self.env(), "dropping an index on {coll:?}: {e}");
                    }
                }
            }
        }
    }

    fn stopping(&self) -> bool {
        lock(&self.doc_locks().indexes.jobs).stop
    }

    // still the same building index? (create/drop/fail may have moved on)
    fn still(&self, coll: &str, gen: u64, state: &IndexState) -> bool {
        self.doc_locks()
            .defs_of(coll)
            .iter()
            .any(|d| d.gen == gen && d.state == *state)
    }

    fn backfill(&self, coll: &str, def: &IndexDef) -> DocResult<()> {
        let locks = self.doc_locks();
        let ck = cursor_key(coll, def.gen);
        loop {
            if self.stopping() || !self.still(coll, def.gen, &IndexState::Building) {
                return Ok(());
            }
            let after = self.get_system(&ck)?;
            let chunk = self.doc_scan_text(coll, after.as_deref(), CHUNK_DOCS, CHUNK_BYTES)?;
            let Some((last, _)) = chunk.last() else {
                // done: ready, if nothing changed it meanwhile
                let mut defs = locks.defs();
                let current = defs.get(coll).cloned().unwrap_or_default();
                if let Some(d) = current
                    .iter()
                    .find(|d| d.gen == def.gen && d.state == IndexState::Building)
                {
                    let ready = IndexDef {
                        state: IndexState::Ready,
                        ..d.clone()
                    };
                    let mut batch = WriteBatch::new();
                    batch.put(&def_key(coll, def.gen), &ready.to_json());
                    batch.delete(&ck);
                    self.write_system(batch)?;
                    let next = current
                        .iter()
                        .map(|x| {
                            if x.gen == def.gen {
                                ready.clone()
                            } else {
                                x.clone()
                            }
                        })
                        .collect();
                    defs.insert(coll.to_string(), Arc::new(next));
                }
                return Ok(());
            };
            let last = last.clone();
            // the chunk's stripes, ascending, held through its commit: a
            // writer can't slip between the read and the entries
            let stripes: BTreeSet<usize> = chunk
                .iter()
                .map(|(id, _)| locks.stripe_index(coll, id))
                .collect();
            let held: Vec<_> = stripes.into_iter().map(|i| locks.stripe_at(i)).collect();
            if !self.still(coll, def.gen, &IndexState::Building) {
                return Ok(());
            }
            let mut batch = WriteBatch::new();
            // the batch stays well under the log's batch limit however many
            // entries the documents have: a full one commits early, and the
            // rest of the chunk comes round again
            let mut done: Option<&str> = None;
            let mut entry_bytes = 0usize;
            for (id, _) in &chunk {
                let Some(text) = self.get_system(&doc_key(coll, id))? else {
                    done = Some(id);
                    continue;
                };
                let doc = load(&text)?;
                let mine = entries(coll, id, def, &doc);
                // the document's other indexes count toward its cap too
                let others: usize = locks
                    .defs_of(coll)
                    .iter()
                    .filter(|d| d.gen != def.gen && d.state.maintained())
                    .map(|d| entries(coll, id, d, &doc).len())
                    .sum();
                if mine.len() + others > MAX_ENTRIES_PER_DOC {
                    drop(held);
                    self.fail(
                        coll,
                        def.gen,
                        format!(
                            "document {id:?} would have more than {MAX_ENTRIES_PER_DOC} index entries"
                        ),
                    );
                    return Ok(());
                }
                let bytes: usize = mine.iter().map(|k| k.len() + 16).sum();
                if done.is_some() && entry_bytes + bytes > CHUNK_ENTRY_BYTES {
                    break;
                }
                entry_bytes += bytes;
                for k in mine {
                    batch.put(&k, "");
                }
                done = Some(id);
            }
            let last = done.unwrap_or(&last);
            batch.put(&ck, last);
            self.write_system(batch)?;
            drop(held);
        }
    }

    // a building index stops: on disk, then in the cache
    fn fail(&self, coll: &str, gen: u64, reason: String) {
        let mut defs = self.doc_locks().defs();
        let current = defs.get(coll).cloned().unwrap_or_default();
        let Some(d) = current
            .iter()
            .find(|d| d.gen == gen && d.state == IndexState::Building)
        else {
            return;
        };
        let failed = IndexDef {
            state: IndexState::Failed(reason),
            ..d.clone()
        };
        let mut batch = WriteBatch::new();
        batch.put(&def_key(coll, gen), &failed.to_json());
        if self.write_system(batch).is_ok() {
            let next = current
                .iter()
                .map(|x| {
                    if x.gen == gen {
                        failed.clone()
                    } else {
                        x.clone()
                    }
                })
                .collect();
            defs.insert(coll.to_string(), Arc::new(next));
        }
    }

    // deletes a dropped index's entries, then its definition
    fn clean_up(&self, coll: &str, def: &IndexDef) -> DocResult<()> {
        let prefix = entry_prefix(coll, def.gen);
        let end = prefix_end(&prefix);
        loop {
            if self.stopping() {
                return Ok(());
            }
            let scan = self.scan_range_system(Some(&prefix), Some(&end))?;
            let keys: Vec<String> = scan
                .iter()?
                .take(DROP_BATCH)
                .map(|r| r.map(|(k, _)| k))
                .collect::<io::Result<_>>()?;
            drop(scan);
            if keys.is_empty() {
                break;
            }
            let mut batch = WriteBatch::new();
            for k in &keys {
                batch.delete(k);
            }
            self.write_system(batch)?;
        }
        let mut defs = self.doc_locks().defs();
        let mut batch = WriteBatch::new();
        batch.delete(&def_key(coll, def.gen));
        batch.delete(&cursor_key(coll, def.gen));
        self.write_system(batch)?;
        if let Some(current) = defs.get(coll).cloned() {
            let next: Vec<IndexDef> = current
                .iter()
                .filter(|d| d.gen != def.gen)
                .cloned()
                .collect();
            if next.is_empty() {
                defs.remove(coll);
            } else {
                defs.insert(coll.to_string(), Arc::new(next));
            }
        }
        Ok(())
    }
}

/// A building index a write is failing.
pub(super) struct Failing {
    coll: String,
    gen: u64,
    path: String,
    reason: String,
}

#[cfg(test)]
pub(super) mod tests;

fn set_state_locked(
    defs: &mut BTreeMap<String, Arc<Vec<IndexDef>>>,
    coll: &str,
    gen: u64,
    state: IndexState,
) {
    if let Some(current) = defs.get(coll) {
        let mut next = current.to_vec();
        if let Some(d) = next.iter_mut().find(|d| d.gen == gen) {
            d.state = state;
        }
        defs.insert(coll.to_string(), Arc::new(next));
    }
}
