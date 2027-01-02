//! The slow requests of the last hour, in memory (#108). Nothing records into
//! it yet: the server comes next.
//!
//! It keeps two things apart. Each query shape has counts in 5-minute buckets,
//! which stay exact whatever happens to the rest. Full entries, with their
//! steps, are kept while they fit in the memory limit, and a busy shape pushes
//! out its own entries before anyone else's.
//!
//! An entry never holds a value, an SQL literal or an error message. The
//! caller must not put one in `shape`; for SQL, use `docs::sql::shape`.
//!
//! One mutex, taken only for kept requests and for readers. Nothing is
//! formatted, no large memory is freed and no other lock is taken under it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::env::EnvRef;
use crate::trace::{Trace, TraceEvent};
use crate::wire::ErrorCode;

/// The least memory a log works with; [`SlowLog::new`] raises less to it.
pub(crate) const MIN_MEMORY: usize = 1 << 20;
/// Shapes counted by name. Past it, new ones share their request's `(other)`.
const MAX_SHAPES: usize = 256;
/// Longest key and user name kept, in bytes.
const MAX_KEY: usize = 256;
/// Longest shape shown, in bytes. All of it tells shapes apart.
const MAX_SHOWN: usize = 1024;
/// Newest entries listed for each shape.
const RECENT: usize = 5;

const HOUR: Duration = Duration::from_secs(3600);
const BUCKET_SECS: u64 = 300;
/// Whole buckets in an hour. One more holds the part before the oldest.
const HOUR_BUCKETS: u64 = 12;
const BUCKETS: usize = HOUR_BUCKETS as usize + 1;

// What the maps use beside the values in them, for the memory limit. A leaf
// has room for 11 pairs and at least 5 in it, except a map's only leaf. The
// tests hold these against the real allocator.
const ENTRY_NODE: usize = 56;
const SHAPE_NODE: usize = 256;
const ARC_HEADER: usize = 16;
const EMPTY_LOG: usize = 1024;

/// What a request can spend time on, in the order of [`Times`].
pub(crate) const CAUSES: [&str; 8] = [
    "read_lock",
    "doc_lock",
    "write_queue",
    "flush_wait",
    "log_write",
    "fsync",
    "block_read",
    "scan",
];
/// Nanoseconds for each of [`CAUSES`].
pub(crate) type Times = [u64; CAUSES.len()];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Ok,
    Cancelled,
    /// Only the code: a message can name a document.
    Error(ErrorCode),
}

/// One kept request.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    /// Set by the log.
    pub id: u64,
    /// When it ended, on [`Env::now`](crate::env::Env::now).
    pub ended: Duration,
    pub total: Duration,
    /// The request's name, such as `FIND`.
    pub kind: &'static str,
    /// All of it when recorded; the log shortens it.
    pub shape: String,
    pub shape_cut: bool,
    pub user: String,
    pub status: Status,
    pub rows_scanned: u64,
    pub rows_returned: u64,
    pub request_bytes: u64,
    pub response_bytes: u64,
    pub key: Option<String>,
    pub key_cut: bool,
    pub times: Times,
    pub trace: Option<Trace>,
}

impl Entry {
    /// Cuts the texts and frees spare room, so that [`Entry::bytes`] is what
    /// it really uses. An entry over `most` bytes loses its steps.
    fn shorten(&mut self, most: usize) {
        self.shape_cut = cut(&mut self.shape, MAX_SHOWN);
        cut(&mut self.user, MAX_KEY);
        self.key_cut = self.key.as_mut().is_some_and(|key| cut(key, MAX_KEY));
        if let Some(trace) = &mut self.trace {
            trace.events.shrink_to_fit();
        }
        if self.bytes() > most {
            if let Some(trace) = &mut self.trace {
                let lost = std::mem::take(&mut trace.events).len() as u64;
                trace.dropped = trace.dropped.saturating_add(lost);
            }
        }
    }

    fn bytes(&self) -> usize {
        size_of::<Entry>()
            + ARC_HEADER
            + ENTRY_NODE
            + self.shape.capacity()
            + self.user.capacity()
            + self.key.as_ref().map_or(0, String::capacity)
            + self.trace.as_ref().map_or(0, |t| {
                t.events.capacity().saturating_mul(size_of::<TraceEvent>())
            })
    }
}

/// The most of `s` that is whole characters and no longer than `max` bytes.
fn start_of(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let end = (0..=max).rev().find(|i| s.is_char_boundary(*i));
    &s[..end.unwrap_or(0)]
}

/// Shortens `s` to `max` bytes, between characters. Says whether it did.
fn cut(s: &mut String, max: usize) -> bool {
    let keep = start_of(s, max).len();
    let long = keep < s.len();
    s.truncate(keep);
    s.shrink_to_fit();
    long
}

fn nanos(d: Duration) -> u64 {
    d.as_nanos().try_into().unwrap_or(u64::MAX)
}

/// Sums over some requests of one shape.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub count: u64,
    pub errors: u64,
    pub total_ns: u64,
    pub max_ns: u64,
    /// The id of the request that took `max_ns`.
    slowest: u64,
    pub rows_scanned: u64,
    pub rows_returned: u64,
    pub times: Times,
}

impl Counts {
    fn of(e: &Entry) -> Self {
        Counts {
            count: 1,
            errors: matches!(e.status, Status::Error(_)) as u64,
            total_ns: nanos(e.total),
            max_ns: nanos(e.total),
            slowest: e.id,
            rows_scanned: e.rows_scanned,
            rows_returned: e.rows_returned,
            times: e.times,
        }
    }

    fn add(&mut self, other: &Counts) {
        if self.count == 0 || other.max_ns > self.max_ns {
            (self.max_ns, self.slowest) = (other.max_ns, other.slowest);
        }
        let add = |a: &mut u64, b: u64| *a = a.saturating_add(b);
        add(&mut self.count, other.count);
        add(&mut self.errors, other.errors);
        add(&mut self.total_ns, other.total_ns);
        add(&mut self.rows_scanned, other.rows_scanned);
        add(&mut self.rows_returned, other.rows_returned);
        for (a, b) in self.times.iter_mut().zip(other.times) {
            add(a, b);
        }
    }
}

/// The 5 minutes a moment falls in, counted from the clock's origin.
fn slot(at: Duration) -> u64 {
    at.as_secs() / BUCKET_SECS
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Name {
    Shape(Arc<str>),
    /// Every shape of this request that had no room of its own.
    Other(&'static str),
}

impl Name {
    fn show(&self) -> (String, bool) {
        match self {
            Name::Shape(s) => {
                let shown = start_of(s, MAX_SHOWN);
                (shown.into(), shown.len() < s.len())
            }
            Name::Other(kind) => (format!("{kind} (other)"), false),
        }
    }
}

/// Entries by id, so the oldest is first.
type Entries = BTreeMap<u64, Arc<Entry>>;

#[derive(Default)]
struct Shape {
    /// When its latest request ended.
    last: Duration,
    /// Each with the slot it counts. The place of slot `n` is `n % BUCKETS`.
    buckets: [(u64, Counts); BUCKETS],
    entries: Entries,
    entry_bytes: usize,
}

impl Shape {
    fn cost(name: &Name) -> usize {
        let text = match name {
            Name::Shape(s) => ARC_HEADER + s.len(),
            Name::Other(_) => 0,
        };
        size_of::<Shape>() + SHAPE_NODE + text
    }

    fn count(&mut self, e: &Entry) {
        self.last = self.last.max(e.ended);
        let now = slot(e.ended);
        let (of, counts) = &mut self.buckets[(now % BUCKETS as u64) as usize];
        if *of < now {
            (*of, *counts) = (now, Counts::default());
        }
        // a later hour may have the bucket already, if this came very late
        if *of == now {
            counts.add(&Counts::of(e));
        }
    }

    /// The sums of this slot and the `back` before it.
    fn sum(&self, now: u64, back: u64) -> Counts {
        let mut sum = Counts::default();
        for (of, counts) in &self.buckets {
            if counts.count > 0 && now.saturating_sub(*of) <= back {
                sum.add(counts);
            }
        }
        sum
    }
}

struct Inner {
    /// Everything below, by the real size of what it holds.
    bytes: usize,
    shapes: BTreeMap<Name, Box<Shape>>,
    /// How many of `shapes` are a [`Name::Shape`], and their cost.
    named: usize,
    named_cost: usize,
    sampled: Entries,
}

/// What a change took out. The caller frees it after the lock.
#[derive(Default)]
struct Removed {
    entries: Vec<Arc<Entry>>,
    shapes: Vec<(Name, Box<Shape>)>,
}

impl Inner {
    /// The name to count `wanted` under: itself if it is known or there is
    /// room, otherwise `(other)`. Takes the place of shapes idle for over an
    /// hour. Shapes may use half the memory, which leaves the rest for entries.
    fn admit(
        &mut self,
        wanted: Name,
        kind: &'static str,
        now: Duration,
        limit: usize,
        removed: &mut Removed,
    ) -> Name {
        let cost = Shape::cost(&wanted);
        if self.shapes.contains_key(&wanted) {
            return wanted;
        }
        if cost > limit / 2 {
            return Name::Other(kind);
        }
        while self.named >= MAX_SHAPES || self.named_cost + cost > limit / 2 {
            let idle = self
                .shapes
                .iter()
                .filter(|(name, s)| {
                    matches!(name, Name::Shape(_)) && now.saturating_sub(s.last) > HOUR
                })
                .min_by_key(|(_, s)| s.last)
                .map(|(name, _)| name.clone());
            let Some((name, shape)) = idle.and_then(|name| self.shapes.remove_entry(&name)) else {
                return Name::Other(kind);
            };
            let old = Shape::cost(&name);
            self.named -= 1;
            self.named_cost -= old;
            self.bytes -= old + shape.entry_bytes;
            removed.shapes.push((name, shape));
        }
        wanted
    }

    /// Counts the entry and keeps it.
    fn insert(&mut self, name: Name, entry: Arc<Entry>, bytes: usize) {
        if !self.shapes.contains_key(&name) {
            let cost = Shape::cost(&name);
            if let Name::Shape(_) = name {
                self.named += 1;
                self.named_cost += cost;
            }
            self.bytes += cost;
        }
        let shape = self.shapes.entry(name).or_default();
        shape.count(&entry);
        shape.entry_bytes += bytes;
        shape.entries.insert(entry.id, entry);
        self.bytes += bytes;
    }

    /// Drops entries until the log is within `limit`: first sampled ones, then
    /// the oldest of the shape that uses the most, except that shape's slowest
    /// of the last hour, and the oldest slowest when nothing else is left.
    fn make_room(&mut self, limit: usize, now: u64, removed: &mut Removed) {
        while self.bytes > limit {
            let entry = if let Some((_, entry)) = self.sampled.pop_first() {
                entry
            } else {
                let shapes = self.shapes.values_mut();
                let busiest = shapes
                    .filter(|s| s.entries.len() > 1)
                    .max_by_key(|s| s.entry_bytes);
                let (shape, id) = if let Some(shape) = busiest {
                    let slowest = shape.sum(now, HOUR_BUCKETS).slowest;
                    let id = shape.entries.keys().find(|id| **id != slowest).copied();
                    (Some(shape), id)
                } else {
                    let shapes = self.shapes.values_mut();
                    let oldest = shapes
                        .filter_map(|s| Some((*s.entries.first_key_value()?.0, s)))
                        .min_by_key(|(id, _)| *id);
                    oldest.map_or((None, None), |(id, s)| (Some(s), Some(id)))
                };
                let (Some(shape), Some(id)) = (shape, id) else {
                    return; // no entries left
                };
                let Some(entry) = shape.entries.remove(&id) else {
                    return;
                };
                shape.entry_bytes -= entry.bytes();
                entry
            };
            self.bytes -= entry.bytes();
            removed.entries.push(entry);
        }
    }
}

/// One shape in a [`Summary`].
#[derive(Debug)]
pub(crate) struct ShapeSummary {
    pub shape: String,
    pub cut: bool,
    pub counts: Counts,
    /// The slowest request counted, unless its entry was dropped.
    pub slowest: Option<Arc<Entry>>,
    /// The newest entries, newest first.
    pub recent: Vec<Arc<Entry>>,
}

#[derive(Debug)]
pub(crate) struct Summary {
    pub up: Duration,
    /// Since the log began, not in the window.
    pub requests: u64,
    pub slow: u64,
    /// What was asked for, in whole buckets. The counts also have the part of
    /// a bucket that is still filling, so they cover up to 5 minutes more.
    pub window: Duration,
    /// In no useful order.
    pub shapes: Vec<ShapeSummary>,
}

pub(crate) struct SlowLog {
    env: EnvRef,
    started: Duration,
    threshold: Duration,
    limit: usize,
    requests: AtomicU64,
    slow: AtomicU64,
    next_id: AtomicU64,
    inner: Mutex<Inner>,
}

impl SlowLog {
    /// Keeps requests that take `threshold` or longer, in `memory` bytes.
    pub(crate) fn new(env: &EnvRef, threshold: Duration, memory: usize) -> Self {
        SlowLog {
            env: env.clone(),
            started: env.now(),
            threshold,
            limit: memory.max(MIN_MEMORY),
            requests: AtomicU64::new(0),
            slow: AtomicU64::new(0),
            // random, so an id from before a restart finds nothing; small
            // enough to stay exact in JavaScript
            next_id: AtomicU64::new(env.next_u64() % (1 << 52)),
            inner: Mutex::new(Inner {
                bytes: EMPTY_LOG,
                shapes: BTreeMap::new(),
                named: 0,
                named_cost: 0,
                sampled: BTreeMap::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // a log that lost a count to a panic is still worth reading
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Counts a request that took `total`. If it says true the request is
    /// slow: build its entry and [`record`](SlowLog::record) it.
    pub(crate) fn is_slow(&self, total: Duration) -> bool {
        self.requests.fetch_add(1, Relaxed);
        let slow = total >= self.threshold;
        if slow {
            self.slow.fetch_add(1, Relaxed);
        }
        slow
    }

    /// Keeps a slow request and returns its id. Older entries make room.
    pub(crate) fn record(&self, entry: Entry) -> u64 {
        let name = Name::Shape(entry.shape.as_str().into());
        let (entry, bytes) = self.prepare(entry);
        let (id, kind, now) = (entry.id, entry.kind, self.env.now());
        let mut removed = Removed::default();
        let mut inner = self.lock();
        let name = inner.admit(name, kind, now, self.limit, &mut removed);
        inner.insert(name, entry, bytes);
        inner.make_room(self.limit, slot(now), &mut removed);
        drop(inner);
        drop(removed);
        id
    }

    /// Keeps a request that wasn't slow. It isn't counted under its shape, and
    /// is the first to go when there is no room.
    pub(crate) fn sample(&self, entry: Entry) -> u64 {
        let (entry, bytes) = self.prepare(entry);
        let (id, now) = (entry.id, self.env.now());
        let mut removed = Removed::default();
        let mut inner = self.lock();
        inner.bytes += bytes;
        inner.sampled.insert(id, entry);
        inner.make_room(self.limit, slot(now), &mut removed);
        drop(inner);
        drop(removed);
        id
    }

    fn prepare(&self, mut entry: Entry) -> (Arc<Entry>, usize) {
        entry.id = self.next_id.fetch_add(1, Relaxed);
        entry.shorten(self.limit / 8);
        let bytes = entry.bytes();
        (Arc::new(entry), bytes)
    }

    /// An entry by its id, if it is still here.
    pub(crate) fn get(&self, id: u64) -> Option<Arc<Entry>> {
        let inner = self.lock();
        let mut all = inner.shapes.values().map(|s| &s.entries);
        all.find_map(|entries| entries.get(&id))
            .or_else(|| inner.sampled.get(&id))
            .cloned()
    }

    /// Every shape with a slow request in the last `window`, which is rounded
    /// up to whole buckets. Zero, or more than an hour, means an hour.
    pub(crate) fn summary(&self, window: Duration) -> Summary {
        let back = match nanos(window).div_ceil(BUCKET_SECS * 1_000_000_000) {
            0 => HOUR_BUCKETS,
            n => n.min(HOUR_BUCKETS),
        };
        let now = self.env.now();
        let inner = self.lock();
        let mut found = Vec::with_capacity(inner.shapes.len());
        for (name, shape) in &inner.shapes {
            let counts = shape.sum(slot(now), back);
            if counts.count == 0 {
                continue;
            }
            let slowest = shape.entries.get(&counts.slowest).cloned();
            let newest = shape.entries.values().rev().take(RECENT);
            let recent: Vec<_> = newest
                .filter(|e| slot(now).saturating_sub(slot(e.ended)) <= back)
                .cloned()
                .collect();
            found.push((name.clone(), counts, slowest, recent));
        }
        drop(inner);
        let shapes = found
            .into_iter()
            .map(|(name, counts, slowest, recent)| {
                let (shape, cut) = name.show();
                ShapeSummary {
                    shape,
                    cut,
                    counts,
                    slowest,
                    recent,
                }
            })
            .collect();
        Summary {
            up: now.saturating_sub(self.started),
            requests: self.requests.load(Relaxed),
            slow: self.slow.load(Relaxed),
            window: Duration::from_secs(back * BUCKET_SECS),
            shapes,
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests;
