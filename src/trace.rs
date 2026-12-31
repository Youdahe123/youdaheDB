//! What one operation did and where its time went (#104).
//!
//! [`Engine::get_traced`](crate::Engine::get_traced) returns a [`Trace`] beside
//! the result. Only a traced call reads the clock or keeps events; a plain
//! `get` is compiled without any of it.
//!
//! A trace never holds a key or a value. It does show how the storage is laid
//! out, and that a missing key was deleted rather than never written, so treat
//! it as something for whoever runs the database, not for its users.

use std::fmt;
use std::time::Duration;

use crate::env::EnvRef;
use crate::memtable::Lookup;

/// Events kept per trace. A lookup makes one per layer it checks, so this is
/// reached only when level 0 has grown very long; [`Trace::totals`] still
/// counts everything past it.
const MAX_EVENTS: usize = 256;

/// The operation that was traced.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Get,
}

/// What a layer had to say about the key.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Found,
    /// A tombstone: the search stops, and the key is missing.
    Deleted,
    NotFound,
    /// The layer couldn't be read. The operation returned the error.
    Error,
}

/// One step of an operation.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Waited for the engine's read lock. Writers and commits of a flush or
    /// compaction hold it exclusively.
    #[non_exhaustive]
    ReadLock,
    /// Looked in a memtable: the active one, or the frozen one being flushed.
    #[non_exhaustive]
    Memtable { frozen: bool, outcome: Outcome },
    /// No table in this level covers the key (level 1 and below, where tables
    /// don't overlap). Levels with no tables aren't reported.
    #[non_exhaustive]
    LevelSkip { level: u8 },
    /// The table's Bloom filter ruled the key out without reading the file.
    #[non_exhaustive]
    BloomSkip { level: u8, table: u64 },
    /// The key sorts before the table's first key, so the file wasn't read.
    #[non_exhaustive]
    RangeSkip { level: u8, table: u64 },
    /// Opened the table, read one block and searched it. `bytes` were asked of
    /// the operating system, which may have had them in memory. `NotFound`
    /// means the Bloom filter let through a key the table doesn't have, or
    /// the table has no filter.
    #[non_exhaustive]
    BlockRead {
        level: u8,
        table: u64,
        offset: u64,
        bytes: u64,
        outcome: Outcome,
    },
}

/// A step, when it began (from the start of the operation) and how long it
/// took. A step can be shorter than the clock's tick and show as zero.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceEvent {
    pub at: Duration,
    pub took: Duration,
    pub step: Step,
}

/// Sums over every step, including those past the event limit.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Time inside the steps. The rest of [`Trace::total`] went between them.
    pub in_steps: Duration,
    pub lock_wait: Duration,
    pub level_skips: u64,
    pub bloom_skips: u64,
    pub range_skips: u64,
    pub block_reads: u64,
    pub block_bytes: u64,
}

/// What one operation did, in order.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trace {
    pub op: Op,
    pub total: Duration,
    pub events: Vec<TraceEvent>,
    /// Events left out of `events` because it was full.
    pub dropped: u64,
    pub totals: Totals,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Get => "get",
        }
    }
}

impl Outcome {
    pub(crate) fn of<E>(found: &Result<Lookup, E>) -> Self {
        match found {
            Ok(Lookup::Found(_)) => Outcome::Found,
            Ok(Lookup::Deleted) => Outcome::Deleted,
            Ok(Lookup::NotFound) => Outcome::NotFound,
            Err(_) => Outcome::Error,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Outcome::Found => "found",
            Outcome::Deleted => "deleted",
            Outcome::NotFound => "not_found",
            Outcome::Error => "error",
        }
    }
}

impl Trace {
    /// One line of JSON with a stable layout. Durations are whole nanoseconds.
    /// Readers must ignore kinds and fields they don't know: later versions
    /// add them without changing `v`.
    pub fn to_json(&self) -> String {
        let events: Vec<String> = self.events.iter().map(event_json).collect();
        let t = &self.totals;
        format!(
            "{{\"v\":1,\"op\":\"{}\",\"total_ns\":{},\"events\":[{}],\"dropped\":{},\
             \"totals\":{{\"in_steps_ns\":{},\"lock_wait_ns\":{},\"level_skips\":{},\
             \"bloom_skips\":{},\"range_skips\":{},\"block_reads\":{},\"block_bytes\":{}}}}}",
            self.op.name(),
            self.total.as_nanos(),
            events.join(","),
            self.dropped,
            t.in_steps.as_nanos(),
            t.lock_wait.as_nanos(),
            t.level_skips,
            t.bloom_skips,
            t.range_skips,
            t.block_reads,
            t.block_bytes,
        )
    }
}

fn event_json(e: &TraceEvent) -> String {
    let step = match e.step {
        Step::ReadLock => "\"read_lock\"".to_string(),
        Step::Memtable { frozen, outcome } => format!(
            "\"memtable\",\"frozen\":{frozen},\"outcome\":\"{}\"",
            outcome.name()
        ),
        Step::LevelSkip { level } => format!("\"level_skip\",\"level\":{level}"),
        Step::BloomSkip { level, table } => {
            format!("\"bloom_skip\",\"level\":{level},\"table\":{table}")
        }
        Step::RangeSkip { level, table } => {
            format!("\"range_skip\",\"level\":{level},\"table\":{table}")
        }
        Step::BlockRead {
            level,
            table,
            offset,
            bytes,
            outcome,
        } => format!(
            "\"block_read\",\"level\":{level},\"table\":{table},\"offset\":{offset},\
             \"bytes\":{bytes},\"outcome\":\"{}\"",
            outcome.name()
        ),
    };
    format!(
        "{{\"at_ns\":{},\"took_ns\":{},\"step\":{step}}}",
        e.at.as_nanos(),
        e.took.as_nanos()
    )
}

fn micros(d: Duration) -> String {
    format!("{:.2} µs", d.as_nanos() as f64 / 1000.0)
}

/// For people: one line per step, when it began, how long it took.
impl fmt::Display for Trace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{} took {}", self.op.name(), micros(self.total))?;
        for e in &self.events {
            write!(f, "  {:>12}  {:>12}  ", micros(e.at), micros(e.took))?;
            match e.step {
                Step::ReadLock => writeln!(f, "read lock")?,
                Step::Memtable { frozen, outcome } => writeln!(
                    f,
                    "{}: {}",
                    if frozen {
                        "frozen memtable"
                    } else {
                        "memtable"
                    },
                    outcome.name().replace('_', " ")
                )?,
                Step::LevelSkip { level } => writeln!(f, "L{level}: no table covers the key")?,
                Step::BloomSkip { level, table } => {
                    writeln!(f, "L{level} table {table}: skipped by its Bloom filter")?
                }
                Step::RangeSkip { level, table } => {
                    writeln!(f, "L{level} table {table}: key is before its first")?
                }
                Step::BlockRead {
                    level,
                    table,
                    offset,
                    bytes,
                    outcome,
                } => writeln!(
                    f,
                    "L{level} table {table}: read {bytes} bytes at {offset}: {}",
                    outcome.name().replace('_', " ")
                )?,
            }
        }
        if self.dropped > 0 {
            writeln!(f, "  {} more steps not listed", self.dropped)?;
        }
        write!(
            f,
            "  {:>12}  {:>12}  between steps",
            "",
            micros(self.total.saturating_sub(self.totals.in_steps))
        )
    }
}

/// The read path is generic over this, so an untraced call is compiled with
/// [`NoTrace`]: no clock reads, no events, no branches.
pub(crate) trait Tracer {
    fn now(&self) -> Duration;
    /// Records a step that began at `began` and has just ended.
    fn step(&mut self, began: Duration, step: impl FnOnce() -> Step);
}

pub(crate) struct NoTrace;

impl Tracer for NoTrace {
    #[inline(always)]
    fn now(&self) -> Duration {
        Duration::ZERO
    }
    #[inline(always)]
    fn step(&mut self, _: Duration, _: impl FnOnce() -> Step) {}
}

pub(crate) struct Recorder<'a> {
    env: &'a EnvRef,
    start: Duration,
    trace: Trace,
}

impl<'a> Recorder<'a> {
    pub(crate) fn new(env: &'a EnvRef, op: Op) -> Self {
        Recorder {
            env,
            start: env.now(),
            trace: Trace {
                op,
                total: Duration::ZERO,
                events: Vec::new(),
                dropped: 0,
                totals: Totals::default(),
            },
        }
    }

    pub(crate) fn finish(mut self) -> Trace {
        self.trace.total = self.env.now().saturating_sub(self.start);
        self.trace
    }
}

impl Tracer for Recorder<'_> {
    fn now(&self) -> Duration {
        self.env.now()
    }

    // Runs under the engine's lock, where a panic would poison it: the
    // subtractions saturate.
    fn step(&mut self, began: Duration, step: impl FnOnce() -> Step) {
        let event = TraceEvent {
            at: began.saturating_sub(self.start),
            took: self.env.now().saturating_sub(began),
            step: step(),
        };
        let t = &mut self.trace.totals;
        t.in_steps = t.in_steps.saturating_add(event.took);
        match event.step {
            Step::ReadLock => t.lock_wait = t.lock_wait.saturating_add(event.took),
            Step::Memtable { .. } => {}
            Step::LevelSkip { .. } => t.level_skips += 1,
            Step::BloomSkip { .. } => t.bloom_skips += 1,
            Step::RangeSkip { .. } => t.range_skips += 1,
            Step::BlockRead { bytes, .. } => {
                t.block_reads += 1;
                t.block_bytes += bytes;
            }
        }
        if self.trace.events.len() < MAX_EVENTS {
            self.trace.events.push(event);
        } else {
            self.trace.dropped += 1;
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests;
