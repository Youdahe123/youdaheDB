//! What one operation did and where its time went (#104).
//!
//! [`Engine::get_traced`](crate::Engine::get_traced),
//! [`put_traced`](crate::Engine::put_traced) and the other `_traced` calls
//! return a [`Trace`] beside the result. Only they read the clock or keep
//! events. A plain `get` is compiled without any of it, and so is a group of
//! writes that nobody traces.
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
    Put,
    Delete,
    /// A [`WriteBatch`](crate::WriteBatch).
    Write,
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
    /// Waited for this write's group commit. Writes that arrive together are
    /// committed as one group, by one of their callers. `led` means this call
    /// did that for the group holding its write, and the wait ends when the
    /// group starts. Otherwise another call did, the wait lasts until the
    /// result came back, and the steps after this one happened during it.
    /// `group_writes` counts the calls in the group; a batch is one.
    #[non_exhaustive]
    QueueWait { led: bool, group_writes: u64 },
    /// Waited for the engine's write lock. Readers and commits of a flush or
    /// compaction hold it too.
    #[non_exhaustive]
    WriteLock,
    /// The memtable was full: waited for the background flush to make room.
    #[non_exhaustive]
    RoomWait,
    /// The log file had reached its size limit: started a new one, which has
    /// fsyncs of its own.
    #[non_exhaustive]
    WalRotate { ok: bool },
    /// Handed the group's log record to the operating system. `bytes` is the
    /// whole record, with every write in the group.
    #[non_exhaustive]
    WalWrite { bytes: u64, ok: bool },
    /// The fsync that makes the group durable.
    #[non_exhaustive]
    WalSync { ok: bool },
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
///
/// No time is in them twice. When another call led a write's group, the
/// group's steps happened during the queue wait, so only `queue_wait` counts.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Time inside the steps. The rest of [`Trace::total`] went between them.
    pub in_steps: Duration,
    /// Waiting for the engine's lock, to read or to write.
    pub lock_wait: Duration,
    pub level_skips: u64,
    pub bloom_skips: u64,
    pub range_skips: u64,
    pub block_reads: u64,
    pub block_bytes: u64,
    pub queue_wait: Duration,
    pub room_wait: Duration,
    pub wal_rotate: Duration,
    pub wal_write: Duration,
    pub wal_sync: Duration,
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
            Op::Put => "put",
            Op::Delete => "delete",
            Op::Write => "write",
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
             \"bloom_skips\":{},\"range_skips\":{},\"block_reads\":{},\"block_bytes\":{},\
             \"queue_wait_ns\":{},\"room_wait_ns\":{},\"wal_rotate_ns\":{},\
             \"wal_write_ns\":{},\"wal_sync_ns\":{}}}}}",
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
            t.queue_wait.as_nanos(),
            t.room_wait.as_nanos(),
            t.wal_rotate.as_nanos(),
            t.wal_write.as_nanos(),
            t.wal_sync.as_nanos(),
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
        Step::QueueWait { led, group_writes } => {
            format!("\"queue_wait\",\"led\":{led},\"group_writes\":{group_writes}")
        }
        Step::WriteLock => "\"write_lock\"".to_string(),
        Step::RoomWait => "\"room_wait\"".to_string(),
        Step::WalRotate { ok } => format!("\"wal_rotate\",\"ok\":{ok}"),
        Step::WalWrite { bytes, ok } => {
            format!("\"wal_write\",\"bytes\":{bytes},\"ok\":{ok}")
        }
        Step::WalSync { ok } => format!("\"wal_sync\",\"ok\":{ok}"),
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

/// For people: one line per step, when it began, how long it took. Steps that
/// happened during the one above them are indented.
impl fmt::Display for Trace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{} took {}", self.op.name(), micros(self.total))?;
        let failed = |ok: bool| if ok { "" } else { ": failed" };
        let mut inside = "";
        for e in &self.events {
            write!(
                f,
                "  {:>12}  {:>12}  {inside}",
                micros(e.at),
                micros(e.took)
            )?;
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
                Step::QueueWait { led, group_writes } => {
                    let who = if led { "this" } else { "another" };
                    writeln!(f, "queue: group of {group_writes}, led by {who} call")?;
                    if !led {
                        inside = "  ";
                    }
                }
                Step::WriteLock => writeln!(f, "write lock")?,
                Step::RoomWait => writeln!(f, "memtable full: waited for a flush")?,
                Step::WalRotate { ok } => writeln!(f, "log: new file{}", failed(ok))?,
                Step::WalWrite { bytes, ok } => {
                    writeln!(f, "log: wrote {bytes} bytes{}", failed(ok))?
                }
                Step::WalSync { ok } => writeln!(f, "log: fsync{}", failed(ok))?,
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

/// The read path and a group's commit are generic over this, so an untraced call is compiled with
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

    /// Adds the group that committed this call's write. `joined` is when the
    /// call queued it, as `ticket`.
    pub(crate) fn add_group(&mut self, joined: Duration, ticket: u64, group: &GroupTiming) {
        let led = group.leader == ticket;
        let waited_until = if led { group.start } else { self.env.now() };
        let queued = TraceEvent {
            at: joined.saturating_sub(self.start),
            took: waited_until.saturating_sub(joined),
            step: Step::QueueWait {
                led,
                group_writes: group.writes,
            },
        };
        self.trace.totals.count(&queued);
        self.trace.push(queued);
        let offset = group.start.saturating_sub(self.start);
        for e in &group.trace.events {
            self.trace.push(TraceEvent {
                at: e.at.saturating_add(offset),
                ..*e
            });
        }
        self.trace.dropped += group.trace.dropped;
        if led {
            self.trace.totals.add(&group.trace.totals);
        }
    }
}

impl Trace {
    fn push(&mut self, event: TraceEvent) {
        if self.events.len() < MAX_EVENTS {
            self.events.push(event);
        } else {
            self.dropped += 1;
        }
    }
}

impl Totals {
    fn count(&mut self, event: &TraceEvent) {
        let add = |sum: &mut Duration| *sum = sum.saturating_add(event.took);
        add(&mut self.in_steps);
        match event.step {
            Step::ReadLock | Step::WriteLock => add(&mut self.lock_wait),
            Step::Memtable { .. } => {}
            Step::LevelSkip { .. } => self.level_skips += 1,
            Step::BloomSkip { .. } => self.bloom_skips += 1,
            Step::RangeSkip { .. } => self.range_skips += 1,
            Step::BlockRead { bytes, .. } => {
                self.block_reads += 1;
                self.block_bytes += bytes;
            }
            Step::QueueWait { .. } => add(&mut self.queue_wait),
            Step::RoomWait => add(&mut self.room_wait),
            Step::WalRotate { .. } => add(&mut self.wal_rotate),
            Step::WalWrite { .. } => add(&mut self.wal_write),
            Step::WalSync { .. } => add(&mut self.wal_sync),
        }
    }

    /// Adds a group's sums. A group only writes, so it has no counts of
    /// tables and blocks.
    fn add(&mut self, group: &Totals) {
        for (sum, more) in [
            (&mut self.in_steps, group.in_steps),
            (&mut self.lock_wait, group.lock_wait),
            (&mut self.room_wait, group.room_wait),
            (&mut self.wal_rotate, group.wal_rotate),
            (&mut self.wal_write, group.wal_write),
            (&mut self.wal_sync, group.wal_sync),
        ] {
            *sum = sum.saturating_add(more);
        }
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
        self.trace.totals.count(&event);
        self.trace.push(event);
    }
}

/// What a group commit did, recorded by its leader for every traced write in
/// the group.
pub(crate) struct GroupRecorder<'a> {
    rec: Recorder<'a>,
    leader: u64,
    writes: u64,
}

pub(crate) struct GroupTiming {
    /// The leader's own ticket, which may be in a later group.
    leader: u64,
    writes: u64,
    /// When the group started, on the environment's clock. The events count
    /// from here.
    start: Duration,
    trace: Trace,
}

impl<'a> GroupRecorder<'a> {
    pub(crate) fn new(env: &'a EnvRef, leader: u64, writes: usize) -> Self {
        GroupRecorder {
            rec: Recorder::new(env, Op::Write),
            leader,
            writes: writes as u64,
        }
    }

    pub(crate) fn finish(self) -> GroupTiming {
        GroupTiming {
            leader: self.leader,
            writes: self.writes,
            start: self.rec.start,
            trace: self.rec.trace,
        }
    }
}

impl Tracer for GroupRecorder<'_> {
    fn now(&self) -> Duration {
        self.rec.now()
    }
    fn step(&mut self, began: Duration, step: impl FnOnce() -> Step) {
        self.rec.step(began, step)
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests;
