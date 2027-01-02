use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::env::{EnvRef, EnvThread};
use crate::log::{log_error, panic_message};
use crate::lsm::{unlink_inputs, Compaction, LsmTree, Options, Stats, COMPACTION_JOBS_PER_RUN};
use crate::rate::{Bucket, Rate};
use crate::trace::{GroupRecorder, GroupTiming, NoTrace, Op, Recorder, Step, Trace, Tracer};

/// A shared database: concurrent readers, one exclusive writer.
///
/// Clones share the same tree and lock. A second open of the same directory
/// fails with `io::ErrorKind::WouldBlock`, including from another process.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<RwLock<LsmTree>>,
    // One flush at a time (#12), so tables commit in the order their
    // memtables froze. Always taken before `inner`, never after, and never
    // together with the compactor's lock.
    flush_lock: Arc<Mutex<()>>,
    // Group commit (#18): writers queue here, and one of them at a time (the
    // leader) writes everything queued as one WAL frame with one fsync, then
    // wakes the rest. Never held while taking `flush_lock` or `inner`.
    commit: Arc<(Mutex<Queue>, Condvar)>,
    // Background flush (#16): a write that fills the memtable only asks the
    // flush thread to run, and a leader that finds the memtable full waits on
    // `bg` for room. Its mutex is a leaf: nothing else is taken while it's held.
    bg: Arc<Bg>,
    // Background compaction (#17): its own thread, lock, rate and cancel.
    comp: Arc<Compactor>,
    // Document stripe locks (#127): leaves, taken before any engine lock
    // and released after the write that follows.
    docs: Arc<crate::docs::Locks>,
    // Graph stripe locks (#97): their own array, so an index job holding
    // every document stripe doesn't stall graph writes. Leaves, taken
    // before any engine lock and never together with document stripes.
    graph: Arc<crate::graph::Locks>,
    // the tree's environment, held here too so background threads can log
    // without taking `inner`, which a panic may have poisoned (#47)
    env: EnvRef,
    // Shared by every clone; the last one dropped stops and joins the
    // threads. They hold `inner`, `flush_lock`, `bg` and `comp`, never this.
    // `None` in the detached handle the index jobs thread (#128) holds.
    _flusher: Option<Arc<Flusher>>,
}

/// A group is everything queued when its leader starts, up to these caps
/// (always at least one request; a batch is never split). There is no wait window: a group is what
/// piled up while the previous fsync was running, so a lone writer pays
/// exactly what it did before.
/// Caps on the frame body (8 bytes of lengths plus key and value per entry)
/// and on entries. The first request is always taken, so one big batch can
/// exceed them alone; `WriteBatch` validation bounds that by MAX_BATCH_BODY.
const GROUP_MAX_BYTES: usize = 1024 * 1024;
const GROUP_MAX_WRITES: usize = 512;

#[derive(Default)]
struct Queue {
    pending: VecDeque<Req>,
    // results for tickets whose group finished, collected by their writers
    done: HashMap<u64, Done>,
    next_ticket: u64,
    // a leader is committing a group right now
    leading: bool,
}

// One caller's write: a single put or delete, or a whole WriteBatch (#70).
// Committed in one frame with whatever else is in its group, never split.
struct Req {
    ticket: u64,
    // None is a delete
    entries: Vec<(String, Option<String>)>,
    // frame body bytes these entries take
    body: usize,
    // its caller wants a trace (#104), so whoever leads its group times it
    traced: bool,
}

fn body_len(key: &str, value: Option<&str>) -> usize {
    8 + key.len() + value.map_or(0, str::len)
}

struct Done {
    result: Result<(), Failure>,
    // what the commit did, if anyone in the group asked for a trace
    timing: Option<Arc<GroupTiming>>,
}

// io::Error isn't Clone, and every writer in a failed group gets the error
#[derive(Clone)]
struct Failure {
    kind: io::ErrorKind,
    msg: String,
}

impl Failure {
    // Every error here came after validation, from a commit that may already
    // be in the log. InvalidInput is reserved for "rejected up front, nothing
    // written", so an OS error of that kind (EINVAL from fsync) is reported
    // as Other: the caller must not skip the retry check.
    fn of(e: &io::Error) -> Self {
        let kind = match e.kind() {
            io::ErrorKind::InvalidInput => io::ErrorKind::Other,
            kind => kind,
        };
        Failure {
            kind,
            msg: e.to_string(),
        }
    }

    fn into_error(self) -> io::Error {
        io::Error::new(self.kind, self.msg)
    }
}

// Hands a group's results back and steps down as leader. If the leader
// panics mid-commit, drop still runs it, failing the whole group, so the
// queue never stays stuck with `leading` set and followers waiting forever.
struct Leader<'a> {
    commit: &'a (Mutex<Queue>, Condvar),
    tickets: Vec<u64>,
    result: Option<Result<(), Failure>>,
    // kept here so that a failure or a panic hands it back too
    timing: Option<GroupRecorder<'a>>,
}

impl Leader<'_> {
    fn finish(mut self, result: Result<(), Failure>) {
        self.result = Some(result);
    }
}

impl Drop for Leader<'_> {
    fn drop(&mut self) {
        let result = self.result.take().unwrap_or_else(|| {
            Err(Failure {
                kind: io::ErrorKind::Other,
                msg: "the write's group commit panicked".into(),
            })
        });
        let timing = self.timing.take().map(|t| Arc::new(t.finish()));
        let (lock, cv) = self.commit;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        for &ticket in &self.tickets {
            q.done.insert(
                ticket,
                Done {
                    result: result.clone(),
                    timing: timing.clone(),
                },
            );
        }
        q.leading = false;
        cv.notify_all();
    }
}

// ---- background flush (#16) ----

#[derive(Default)]
struct Bg {
    state: Mutex<BgState>,
    // to the flush thread: a flush was requested, or shutdown
    wake: Condvar,
    // to writers and tests: `generation` moved
    room: Condvar,
}

#[derive(Default)]
struct BgState {
    requested: bool,
    // the thread is running a requested flush
    busy: bool,
    shutdown: bool,
    // the thread is gone (shut down, or died): waiting for it is an error
    exited: bool,
    // bumped whenever room may have appeared (a memtable froze, a flush or
    // compaction finished or failed). A writer reads it before checking
    // fullness and waits only while it is unchanged, so no wakeup is lost.
    generation: u64,
}

// Background compaction (#17).
#[derive(Default)]
struct Compactor {
    // One compaction at a time, background or manual: only a compaction
    // changes L1+ or removes tables, so a job's inputs stay put while it
    // merges without the engine lock. Taken before `inner`, never after.
    lock: Mutex<()>,
    bg: Bg,
    rate: Rate,
    // manual compact() calls waiting for `lock`: the background job stops
    // at its next entry, and no new one starts, so they get in
    manual: AtomicUsize,
    // shutdown: the running job stops at its next entry
    stop: AtomicBool,
}

impl Compactor {
    fn guard(&self) -> MutexGuard<'_, ()> {
        // a panicking compaction leaves nothing behind the lock (its job's
        // drop deletes its outputs), so poisoning is ignored
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    // the background job should give way
    fn yielding(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.manual.load(Ordering::Relaxed) > 0
    }
}

fn flush_thread_gone() -> io::Error {
    io::Error::other("the background flush thread has stopped; reopen the database")
}

impl Bg {
    fn state(&self) -> MutexGuard<'_, BgState> {
        // nothing panics while holding it, so poisoning carries no meaning
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn request(&self) {
        self.state().requested = true;
        self.wake.notify_one();
    }

    fn bump(&self) {
        self.state().generation += 1;
        self.room.notify_all();
    }

    fn generation(&self) -> io::Result<u64> {
        let s = self.state();
        if s.exited {
            return Err(flush_thread_gone());
        }
        Ok(s.generation)
    }

    fn wait_room(&self, seen: u64) -> io::Result<()> {
        let mut s = self.state();
        while s.generation == seen && !s.exited {
            s = self.room.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        if s.exited {
            return Err(flush_thread_gone());
        }
        Ok(())
    }
}

// Stops the background threads when the last Engine clone goes away:
// compaction first (its job stops at the next entry, and its exit wakes a
// flush thread waiting on the L0 stop), then the flush thread.
struct Flusher {
    env: EnvRef,
    bg: Arc<Bg>,
    comp: Arc<Compactor>,
    docs: Arc<crate::docs::Locks>,
    // the index jobs thread (#128): it writes, so it stops first, while the
    // flush thread can still make room for it
    jobs: Mutex<Option<Box<dyn EnvThread>>>,
    // in a Mutex only so the Engine stays Sync; Drop has &mut
    thread: Mutex<Option<Box<dyn EnvThread>>>,
    compactor: Mutex<Option<Box<dyn EnvThread>>>,
}

fn stop_worker(env: &EnvRef, bg: &Bg, thread: Option<Box<dyn EnvThread>>, name: &str) {
    bg.state().shutdown = true;
    bg.wake.notify_all();
    if let Some(thread) = thread {
        if let Err(panic) = thread.join() {
            let msg = panic_message(&*panic);
            log_error!(env, "the background {name} thread panicked: {msg}");
        }
    }
}

impl Drop for Flusher {
    fn drop(&mut self) {
        self.comp.stop.store(true, Ordering::Relaxed);
        let take = |m: &mut Mutex<Option<Box<dyn EnvThread>>>| {
            m.get_mut().unwrap_or_else(|e| e.into_inner()).take()
        };
        if let Some(jobs) = take(&mut self.jobs) {
            self.docs.stop_jobs();
            if let Err(panic) = jobs.join() {
                let msg = panic_message(&*panic);
                log_error!(self.env, "the background index thread panicked: {msg}");
            }
        }
        let (compactor, thread) = (take(&mut self.compactor), take(&mut self.thread));
        stop_worker(&self.env, &self.comp.bg, compactor, "compaction");
        stop_worker(&self.env, &self.bg, thread, "flush");
    }
}

// Sets `exited` however the thread ends, so writers waiting for room get an
// error instead of waiting forever on a thread that is gone.
struct Exiting<'a>(&'a Bg);

impl Drop for Exiting<'_> {
    fn drop(&mut self) {
        let mut s = self.0.state();
        s.exited = true;
        s.busy = false;
        s.generation += 1;
        self.0.room.notify_all();
    }
}

// What a flush needs, borrowed from an Engine or held by the flush thread.
struct Parts<'a> {
    env: &'a EnvRef,
    inner: &'a RwLock<LsmTree>,
    flush_lock: &'a Mutex<()>,
    bg: &'a Bg,
    comp: &'a Compactor,
}

impl<'a> Parts<'a> {
    fn read(&self) -> io::Result<RwLockReadGuard<'a, LsmTree>> {
        // wall-clock lock wait for the contention benchmark, not engine logic
        #[cfg(test)]
        #[allow(clippy::disallowed_methods)]
        let start = std::time::Instant::now();
        let result = self
            .inner
            .read()
            .map_err(|_| io::Error::other("engine lock poisoned"));
        #[cfg(test)]
        benchmark::record_wait(start.elapsed());
        result
    }

    fn write_lock(&self) -> io::Result<RwLockWriteGuard<'a, LsmTree>> {
        // wall-clock lock wait for the contention benchmark, not engine logic
        #[cfg(test)]
        #[allow(clippy::disallowed_methods)]
        let start = std::time::Instant::now();
        let result = self
            .inner
            .write()
            .map_err(|_| io::Error::other("engine lock poisoned"));
        #[cfg(test)]
        benchmark::record_wait(start.elapsed());
        result
    }

    // a panic mid-flush leaves nothing inconsistent behind the lock (the
    // frozen memtable stays and is retried), so poisoning is ignored
    fn flush_guard(&self) -> MutexGuard<'a, ()> {
        self.flush_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    // One flush: freeze (or retry the frozen memtable), write the table
    // without the write lock (#12), commit, then leveled compaction. Returns
    // None if there was nothing to do, else whether it was a retry. The
    // caller holds flush_lock. Room appears when the memtable freezes, and
    // the flush ending (either way) is announced too.
    fn flush_once(&self, force: bool) -> io::Result<Option<bool>> {
        let Some(job) = self.write_lock()?.begin_flush(force)? else {
            return Ok(None);
        };
        let retried = job.retry;
        self.bg.bump();
        let written = job.write();
        let committed = self
            .write_lock()
            .and_then(|mut db| db.finish_flush(job, written));
        self.bg.bump();
        // a new L0 table: leveled compaction (#10) runs on its own thread now
        if committed.is_ok() {
            self.comp.bg.request();
        }
        committed.map(|()| Some(retried))
    }

    // The L0 stop (#17): while L0 is at l0_stop, the flush thread waits for
    // compaction to drain it, and writers then wait for room. It doesn't
    // wait if compaction is paused (failed) or gone: L0 then just grows,
    // which beats stopping every write. The generation is read before L0 is
    // counted, so a compaction finishing in between isn't missed.
    fn wait_for_l0(&self) {
        loop {
            let Ok(seen) = self.comp.bg.generation() else {
                return;
            };
            let stopped = self.read().map(|db| db.l0_stopped()).unwrap_or(false);
            if !stopped || self.comp.stop.load(Ordering::Relaxed) {
                return;
            }
            self.comp.bg.request();
            if self.comp.bg.wait_room(seen).is_err() {
                return;
            }
        }
    }

    // One background round: up to COMPACTION_JOBS_PER_RUN jobs, each picked
    // and reserved under the write lock, merged without it at the configured
    // rate, and committed under it again. Gives way between entries to
    // shutdown or a waiting compact(); the cancelled job deletes its outputs.
    fn compact_round(&self) -> io::Result<()> {
        let _compacting = self.comp.guard();
        for _ in 0..COMPACTION_JOBS_PER_RUN {
            if self.comp.yielding() {
                return Ok(());
            }
            let (step, env, dir) = {
                let mut db = self.write_lock()?;
                let (env, dir) = db.env_and_dir();
                (db.begin_compaction(false)?, env, dir)
            };
            let job = match step {
                None => return Ok(()),
                Some(Compaction::Moved) => {
                    self.comp.bg.bump();
                    continue;
                }
                Some(Compaction::Merge(job)) => job,
            };
            let yielding = || self.comp.yielding();
            let mut bucket = Bucket::new(&env, &self.comp.rate, &yielding);
            let finished = match job.write(&mut |bytes| bucket.charge(bytes)) {
                // a cancelled or failed merge deletes its outputs without the
                // write lock; the lock is taken only to pause on a failure
                Err(e) => {
                    drop(job);
                    if e.kind() != io::ErrorKind::Interrupted {
                        self.write_lock()?.pause_compaction();
                    }
                    Err(e)
                }
                Ok(outputs) => self
                    .write_lock()
                    .and_then(|mut db| db.finish_compaction(job, Ok(outputs))),
            };
            self.comp.bg.bump();
            match finished {
                Ok(old) => unlink_inputs(&env, &dir, &old),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    // Without `force`, only a full memtable is flushed (or a frozen one
    // retried when no flush has failed). Forced: at most two passes, one for
    // a memtable an earlier failed flush left frozen and one for the
    // memtable as it was when this call started. Looping until the memtable
    // is empty would never end while other threads keep writing.
    fn flush_unlocked(&self, force: bool) -> io::Result<()> {
        let _flushing = self.flush_guard();
        let passes = if force { 2 } else { 1 };
        let mut result = Ok(());
        for _ in 0..passes {
            match self.flush_once(force) {
                Ok(Some(true)) => continue,
                Ok(_) => break,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        // however it ended, room may have changed: waiting writers re-check
        // (flush_once already bumps on its paths, but not when begin_flush
        // fails)
        self.bg.bump();
        result
    }
}

// The background flush thread (#16). Waits for a request, flushes, repeats.
// A failed flush is not retried in a loop: flush_error is sticky, writers get
// an error once the memtable fills again, and an explicit flush() or a reopen
// retries. At shutdown it makes one attempt at a frozen memtable (the flush
// that was pending) and exits whatever happens; a full active memtable is
// left in the WAL, which replays it on open.
fn flush_thread(parts: Parts<'_>) {
    let bg = parts.bg;
    let _exiting = Exiting(bg);
    loop {
        {
            let mut s = bg.state();
            while !s.requested && !s.shutdown {
                s = bg.wake.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            if s.shutdown {
                break;
            }
            s.requested = false;
            s.busy = true;
        }
        parts.wait_for_l0();
        run_caught(
            &parts,
            bg,
            "flush",
            |p| p.flush_unlocked(false),
            |db, msg| db.set_flush_error(msg),
        );
        // more to do if the memtable filled again during that flush
        let again = parts
            .read()
            .map(|db| db.memtable_full() && !db.flush_failed())
            .unwrap_or(false);
        let mut s = bg.state();
        s.busy = false;
        if again {
            s.requested = true;
        }
        s.generation += 1;
        bg.room.notify_all();
    }
    let pending = parts.read().map(|db| db.has_frozen()).unwrap_or(false);
    if pending {
        run_caught(
            &parts,
            bg,
            "flush",
            |p| {
                let _flushing = p.flush_guard();
                p.flush_once(true).map(drop)
            },
            |db, msg| db.set_flush_error(msg),
        );
    }
}

// The background compaction thread (#17). Waits for a request (a flush
// committed, open, or compact()), runs a round, and asks itself again while
// work is left: the flush thread may be waiting on the L0 stop, and nothing
// else would ask. A failed compaction pauses it until reopen, as before.
fn compact_thread(parts: Parts<'_>) {
    let bg = &parts.comp.bg;
    let _exiting = Exiting(bg);
    loop {
        {
            let mut s = bg.state();
            while !s.requested && !s.shutdown {
                s = bg.wake.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            if s.shutdown {
                break;
            }
            s.requested = false;
            s.busy = true;
        }
        run_caught(
            &parts,
            bg,
            "compaction",
            |p| p.compact_round(),
            |db, _| db.pause_compaction(),
        );
        // not while giving way: a waiting compact() asks again when it's done,
        // and re-asking now would only spin against it for the lock
        let again = !parts.comp.yielding()
            && parts
                .read()
                .map(|db| db.wants_compaction())
                .unwrap_or(false);
        let mut s = bg.state();
        s.busy = false;
        if again {
            s.requested = true;
        }
        s.generation += 1;
        bg.room.notify_all();
    }
}

// Runs a flush or compaction on its background thread. Errors are logged
// (flush_error or the compaction pause is already set); a panic is recorded
// the same way by `on_panic`, so writers get an error once the memtable is
// full rather than wait for a flush that died.
fn run_caught(
    parts: &Parts<'_>,
    worker: &Bg,
    what: &str,
    f: impl FnOnce(&Parts<'_>) -> io::Result<()>,
    on_panic: impl FnOnce(&mut LsmTree, String),
) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(parts))) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log_error!(parts.env, "background {what} failed: {e}"),
        Err(panic) => {
            let msg = panic_message(&*panic);
            log_error!(parts.env, "background {what} panicked: {msg}");
            // a panic under the write lock poisoned it, and every later call
            // already fails; otherwise record it as a failure
            if let Ok(mut db) = parts.write_lock() {
                on_panic(&mut db, format!("background {what} panicked: {msg}"));
            }
            worker.bump();
        }
    }
}

/// A consistent read view that streams entries without collecting the dataset.
///
/// Holds a read lock until dropped, including after an iterator is exhausted.
/// Keep its scope short: writers wait for this guard, and so does the commit
/// at the end of a flush, so a long scan can stall writers once the next
/// memtable fills. Do not call other Engine
/// methods while holding it (even a recursive read can deadlock behind a queued
/// writer on some platforms). Use `iter()` to read this view instead.
#[must_use = "a scan guard holds a read lock until dropped"]
pub struct Scan<'a> {
    tree: RwLockReadGuard<'a, LsmTree>,
    selection: Selection,
    // public scans skip the reserved range (see SYSTEM_PREFIX)
    hide_system: bool,
}

/// Keys starting with NUL belong to youdaheDB itself: documents (#127), and
/// later indexes and the graph. The public key-value API refuses to write
/// them and scans skip them, so a user's `put` can never overwrite a
/// document. The range is exactly `["\0", "\u{1}")`: the empty key and
/// everything from `"\u{1}"` on stay ordinary keys.
pub const SYSTEM_PREFIX: char = '\0';
const SYSTEM_END: &str = "\u{1}";

pub(crate) fn is_system_key(key: &str) -> bool {
    key.starts_with(SYSTEM_PREFIX)
}

pub(crate) fn check_user_key(key: &str) -> io::Result<()> {
    if is_system_key(key) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "keys starting with a NUL byte are reserved for youdaheDB's own data",
        ));
    }
    Ok(())
}

type Rows<'a> = Box<dyn Iterator<Item = io::Result<(String, String)>> + 'a>;

enum Selection {
    All,
    Range {
        start: Option<String>,
        end: Option<String>,
    },
    Prefix(String),
}

impl Scan<'_> {
    /// Streams sorted live entries, retaining only the merge iterator's state.
    /// I/O errors can occur both when opening the sources and while iterating.
    pub fn iter(&self) -> io::Result<impl Iterator<Item = io::Result<(String, String)>> + '_> {
        if !self.hide_system {
            return self.iter_raw();
        }
        // the reserved range is skipped, not clamped: [start, "\0") then
        // ["\u{1}", end), both from the same locked view
        let (start, end) = match &self.selection {
            Selection::All => (None, None),
            Selection::Range { start, end } => (start.as_deref(), end.as_deref()),
            // a prefix that isn't empty can't reach the reserved range
            // unless it starts with NUL, and then nothing matches
            Selection::Prefix(p) if is_system_key(p) => {
                return Ok(Box::new(std::iter::empty()) as Rows<'_>)
            }
            Selection::Prefix(p) if !p.is_empty() => return self.iter_raw(),
            Selection::Prefix(_) => (None, None),
        };
        let below = match end {
            Some(e) if e <= "\0" => end,
            _ => Some("\0"),
        };
        let above = match start {
            Some(s) if s >= SYSTEM_END => start,
            _ => Some(SYSTEM_END),
        };
        let mut rows: Rows<'_> = Box::new(std::iter::empty());
        if start.is_none_or(|s| s < "\0") {
            rows = Box::new(rows.chain(self.range(start, below)?));
        }
        if end.is_none_or(|e| e > SYSTEM_END) {
            rows = Box::new(rows.chain(self.range(above, end)?));
        }
        Ok(rows)
    }

    fn range(&self, start: Option<&str>, end: Option<&str>) -> io::Result<Rows<'_>> {
        let overlaps =
            |lo: &str, hi: &str| start.is_none_or(|s| hi >= s) && end.is_none_or(|e| lo < e);
        Ok(Box::new(
            self.tree
                .scan_merge_within(start, &overlaps)?
                .with_range(start, end)
                .live(),
        ))
    }

    fn iter_raw(&self) -> io::Result<Rows<'_>> {
        // each source seeks to the start and tables outside the bounds are
        // skipped, so a scan costs the keys it returns (plus one block per
        // table), not every key before its start
        Ok(Box::new(
            match &self.selection {
                Selection::All => self.tree.scan_merge()?,
                Selection::Range { start, end } => {
                    let (start, end) = (start.as_deref(), end.as_deref());
                    let overlaps = |lo: &str, hi: &str| {
                        start.is_none_or(|s| hi >= s) && end.is_none_or(|e| lo < e)
                    };
                    self.tree
                        .scan_merge_within(start, &overlaps)?
                        .with_range(start, end)
                }
                Selection::Prefix(p) => {
                    // keys with the prefix are one contiguous run starting at p, so
                    // a table overlaps it if it reaches p and does not start past
                    // the run
                    let overlaps = |lo: &str, hi: &str| {
                        hi >= p.as_str() && (lo <= p.as_str() || lo.starts_with(p.as_str()))
                    };
                    self.tree
                        .scan_merge_within(Some(p), &overlaps)?
                        .with_prefix(p)
                }
            }
            .live(),
        ))
    }
}

/// Puts and deletes to apply together with [`Engine::write`] (#70).
#[derive(Clone, Debug, Default)]
pub struct WriteBatch {
    // None is a delete
    entries: Vec<(String, Option<String>)>,
    // log frame body bytes, checked against MAX_BATCH_BODY on write
    body: usize,
}

impl WriteBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&mut self, key: &str, value: &str) -> &mut Self {
        self.body += body_len(key, Some(value));
        self.entries
            .push((key.to_string(), Some(value.to_string())));
        self
    }

    pub fn delete(&mut self, key: &str) -> &mut Self {
        self.body += body_len(key, None);
        self.entries.push((key.to_string(), None));
        self
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The batch's size in the log, checked against the 16 MiB limit.
    pub(crate) fn body(&self) -> usize {
        self.body
    }

    fn check_user_keys(&self) -> io::Result<()> {
        self.entries.iter().try_for_each(|(k, _)| check_user_key(k))
    }

    fn validate(&self) -> io::Result<()> {
        for (k, v) in &self.entries {
            crate::record::check_size(k, v.as_deref())?;
        }
        if self.body > crate::record::MAX_BATCH_BODY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "batch is {} bytes in the log, max {}",
                    self.body,
                    crate::record::MAX_BATCH_BODY
                ),
            ));
        }
        Ok(())
    }
}

impl Engine {
    /// Exclusively opens a directory and replays its write-ahead log.
    /// The directory becomes available again when the last clone is dropped.
    /// That drop stops the background flush thread (#16): it waits for a
    /// flush in progress, makes one attempt at a memtable waiting to be
    /// flushed, and leaves the rest in the log for the next open to replay.
    pub fn open(dir: &str) -> io::Result<Self> {
        Self::open_with_env(&crate::env::std_env(), dir)
    }

    /// Like [`Engine::open`], with every file, clock and randomness call
    /// going through `env` instead of straight to the OS.
    pub fn open_with_env(env: &EnvRef, dir: &str) -> io::Result<Self> {
        Self::open_with_options(env, dir, Options::default())
    }

    /// Opens `cfg.storage.dir` with the configured memtable size,
    /// compaction settings and rate limit (#22), and sets `env`'s logger to
    /// the configured level and format (#47). Validates `cfg` first: an
    /// out-of-range setting is an `InvalidInput` error, before anything on
    /// disk is touched.
    pub fn open_with_config(env: &EnvRef, cfg: &crate::config::Config) -> io::Result<Self> {
        cfg.validate()?;
        // set before opening: opening runs crash recovery, which can log
        env.logger().set_level(cfg.log.level);
        env.logger().set_format(cfg.log.format);
        let db = Self::open_with_options(env, &cfg.storage.dir, cfg.lsm_options())?;
        db.set_compaction_rate(cfg.compaction.rate_limit_per_sec);
        Ok(db)
    }

    // compaction settings other than the defaults: in-crate tests and the
    // #17 benchmark
    pub(crate) fn open_with_options(env: &EnvRef, dir: &str, opts: Options) -> io::Result<Self> {
        let tree = LsmTree::open_with_env(env, dir, opts)?;
        // levels may already be over target from before; asked only then,
        // so an idle open never queues for the write lock
        let behind = tree.wants_compaction();
        let inner = Arc::new(RwLock::new(tree));
        let flush_lock = Arc::new(Mutex::new(()));
        let bg = Arc::new(Bg::default());
        let comp = Arc::new(Compactor::default());
        // each thread owns clones of the shared parts; the Flusher stops and
        // joins them, so a thread that failed to start is stopped too
        let docs: Arc<crate::docs::Locks> = Arc::default();
        let mut flusher = Flusher {
            env: env.clone(),
            bg: bg.clone(),
            comp: comp.clone(),
            docs: docs.clone(),
            jobs: Mutex::new(None),
            thread: Mutex::new(None),
            compactor: Mutex::new(None),
        };
        let worker = |name: &str, run: fn(Parts<'_>)| {
            let (own_env, inner, flush_lock, bg, comp) = (
                env.clone(),
                inner.clone(),
                flush_lock.clone(),
                bg.clone(),
                comp.clone(),
            );
            env.spawn(
                name,
                Box::new(move || {
                    run(Parts {
                        env: &own_env,
                        inner: &inner,
                        flush_lock: &flush_lock,
                        bg: &bg,
                        comp: &comp,
                    })
                }),
            )
        };
        *flusher.thread.get_mut().unwrap_or_else(|e| e.into_inner()) =
            Some(worker("youdahedb-flush", flush_thread)?);
        *flusher
            .compactor
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) =
            Some(worker("youdahedb-compact", compact_thread)?);
        if behind {
            comp.bg.request();
        }
        let engine = Self {
            inner,
            flush_lock,
            commit: Arc::default(),
            _flusher: Some(Arc::new(flusher)),
            bg,
            comp,
            docs,
            graph: Arc::default(),
            env: env.clone(),
        };
        engine.start_index_jobs(env)?;
        Ok(engine)
    }

    // A handle for the index jobs thread: everything but the Flusher, so
    // it doesn't keep the engine open; the Flusher joins it first.
    pub(crate) fn detached(&self) -> Engine {
        Engine {
            _flusher: None,
            ..self.clone()
        }
    }

    pub(crate) fn set_jobs_thread(&self, t: Box<dyn EnvThread>) {
        if let Some(f) = &self._flusher {
            *f.jobs.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
        }
    }

    pub(crate) fn doc_locks(&self) -> &crate::docs::Locks {
        &self.docs
    }

    pub(crate) fn graph_locks(&self) -> &crate::graph::Locks {
        &self.graph
    }

    /// The environment this engine runs on, for its clock (#99) and log (#47).
    pub(crate) fn env(&self) -> &EnvRef {
        &self.env
    }

    // Queues one request and returns once it is durable, or failed (#18).
    // Whichever writer finds no leader running becomes the leader: it takes
    // the front of the queue as a group, commits it under the write lock with
    // one fsync, posts every result, and keeps going until its own request is
    // done. Requests in a group are applied in queue order, entries within a
    // request in their own order: the same order replay sees in the log.
    // The caller has validated the entries (an invalid request must fail
    // alone, not its whole group).
    // With `trace`, the group is timed and its steps are added to it. A group
    // nobody traces reads no clock.
    fn commit_entries(
        &self,
        entries: Vec<(String, Option<String>)>,
        body: usize,
        trace: Option<&mut Recorder<'_>>,
    ) -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let joined = trace.as_ref().map(|t| t.now());
        let (lock, cv) = &*self.commit;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        let ticket = q.next_ticket;
        q.next_ticket += 1;
        q.pending.push_back(Req {
            ticket,
            entries,
            body,
            traced: trace.is_some(),
        });
        loop {
            if let Some(done) = q.done.remove(&ticket) {
                drop(q);
                if let (Some(trace), Some(joined), Some(group)) = (trace, joined, done.timing) {
                    trace.add_group(joined, ticket, &group);
                }
                return done.result.map_err(Failure::into_error);
            }
            if q.leading {
                q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            q.leading = true;
            let mut group = Vec::new();
            let (mut g_entries, mut g_body) = (0, 0);
            while let Some(req) = q.pending.front() {
                // count what the request adds, so a group that fits the caps
                // always fits a frame, and nobody fails for a neighbour's size
                if !group.is_empty()
                    && (g_entries + req.entries.len() > GROUP_MAX_WRITES
                        || g_body + req.body > GROUP_MAX_BYTES)
                {
                    break;
                }
                g_entries += req.entries.len();
                g_body += req.body;
                group.extend(q.pending.pop_front());
            }
            drop(q);

            let mut leader = Leader {
                commit: &self.commit,
                tickets: group.iter().map(|r| r.ticket).collect(),
                result: None,
                timing: None,
            };
            // after the guard exists, so a trip fails the group instead of
            // leaving `leading` set and every writer waiting forever
            debug_assert!(g_body <= crate::record::MAX_BATCH_BODY);
            let entries: Vec<(&str, Option<&str>)> = group
                .iter()
                .flat_map(|r| r.entries.iter())
                .map(|(k, v)| (k.as_str(), v.as_deref()))
                .collect();
            let committed = if group.iter().any(|r| r.traced) {
                let timing = GroupRecorder::new(&self.env, ticket, group.len());
                self.commit_with_room(&entries, leader.timing.insert(timing))
            } else {
                self.commit_with_room(&entries, &mut NoTrace)
            };
            match committed {
                Ok(()) => leader.finish(Ok(())),
                Err(e) => leader.finish(Err(Failure::of(&e))),
            }
            q = lock.lock().unwrap_or_else(|e| e.into_inner());
        }
    }

    fn commit_write(
        &self,
        key: &str,
        value: Option<&str>,
        trace: Option<&mut Recorder<'_>>,
    ) -> io::Result<()> {
        // an oversized write fails alone instead of failing its whole group
        crate::record::check_size(key, value)?;
        let body = body_len(key, value);
        let entries = vec![(key.to_string(), value.map(str::to_string))];
        self.commit_entries(entries, body, trace)
    }

    fn parts(&self) -> Parts<'_> {
        Parts {
            env: &self.env,
            inner: &self.inner,
            flush_lock: &self.flush_lock,
            bg: &self.bg,
            comp: &self.comp,
        }
    }

    // The leader's commit (#16). If the memtable is full, the group waits for
    // room (the flush thread freezing it, or finishing the previous flush)
    // instead of growing memory: active + frozen stay within 2 x (capacity +
    // one group or batch). With a failed flush outstanding it doesn't wait:
    // commit_group refuses with that error. A group that fills the memtable
    // asks the flush thread to run and returns; no writer does flush I/O.
    fn commit_with_room<T: Tracer>(
        &self,
        entries: &[(&str, Option<&str>)],
        tracer: &mut T,
    ) -> io::Result<()> {
        loop {
            let seen = self.bg.generation()?;
            let began = tracer.now();
            let db = self.write_lock();
            tracer.step(began, || Step::WriteLock);
            let mut db = db?;
            if db.memtable_full() && !db.flush_failed() {
                drop(db);
                let began = tracer.now();
                self.bg.request();
                let room = self.bg.wait_room(seen);
                tracer.step(began, || Step::RoomWait);
                room?;
                continue;
            }
            db.commit_group(entries, tracer)?;
            if db.memtable_full() {
                drop(db);
                self.bg.request();
            }
            return Ok(());
        }
    }

    #[cfg(test)]
    pub(crate) fn flush_guard(&self) -> MutexGuard<'_, ()> {
        self.parts().flush_guard()
    }

    fn read(&self) -> io::Result<RwLockReadGuard<'_, LsmTree>> {
        self.parts().read()
    }

    fn write_lock(&self) -> io::Result<RwLockWriteGuard<'_, LsmTree>> {
        self.parts().write_lock()
    }

    /// Reads the newest value, or `None` for a missing or deleted key.
    pub fn get(&self, key: &str) -> io::Result<Option<String>> {
        check_user_key(key)?;
        self.get_system(key)
    }

    /// [`Engine::get`], and a [`Trace`] of what it did: the lock wait, each
    /// memtable and table it checked or skipped, and how long each took
    /// (#104). The trace comes back even when the read fails.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// let db = youdaheDB::Engine::open("data")?;
    /// let (value, trace) = db.get_traced("user:1");
    /// println!("{:?}\n{trace}", value?);
    /// # Ok(())
    /// # }
    /// ```
    pub fn get_traced(&self, key: &str) -> (io::Result<Option<String>>, Trace) {
        let mut rec = Recorder::new(&self.env, Op::Get);
        let result = check_user_key(key).and_then(|()| {
            let began = rec.now();
            let tree = self.read();
            rec.step(began, || Step::ReadLock);
            tree?.get_with(key, &mut rec)
        });
        (result, rec.finish())
    }

    /// Runs `body` while readers have to wait, as a commit makes them.
    #[cfg(test)]
    pub(crate) fn with_readers_blocked(&self, body: impl FnOnce()) {
        let _held = self.write_lock().unwrap();
        body();
    }

    #[cfg(test)]
    pub(crate) fn set_memtable_capacity_for_test(&self, bytes: usize) {
        self.write_lock().unwrap().set_memtable_capacity(bytes);
    }

    /// Freezes the memtable as a flush would, and leaves it there.
    #[cfg(test)]
    pub(crate) fn freeze_for_test(&self) {
        let job = self.write_lock().unwrap().begin_flush(true).unwrap();
        assert!(job.is_some(), "nothing to freeze");
    }

    /// [`Engine::get`] for reserved keys too.
    pub(crate) fn get_system(&self, key: &str) -> io::Result<Option<String>> {
        self.read()?.get(key)
    }

    /// Writes durably before returning. A write that fills the memtable hands
    /// it to the background flush thread and returns (#16). If the next
    /// memtable fills before that flush is done, writes wait for it; if a
    /// flush has failed, they return its error instead.
    /// An I/O error does not guarantee that the write was rolled back.
    ///
    /// Concurrent writers share fsyncs (#18): writes that arrive while one
    /// fsync is running are written together and synced once, and each call
    /// still returns only after its own write is on disk.
    pub fn put(&self, key: &str, value: &str) -> io::Result<()> {
        check_user_key(key)?;
        self.commit_write(key, Some(value), None)
    }

    /// [`Engine::put`], and a [`Trace`] of what it did: the wait for its group
    /// commit, and how long the group's log write, fsync and waits took
    /// (#104). The trace comes back even when the write fails.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// let db = youdaheDB::Engine::open("data")?;
    /// let (result, trace) = db.put_traced("user:1", "ada");
    /// println!("{trace}");
    /// result
    /// # }
    /// ```
    pub fn put_traced(&self, key: &str, value: &str) -> (io::Result<()>, Trace) {
        let mut rec = Recorder::new(&self.env, Op::Put);
        let result =
            check_user_key(key).and_then(|()| self.commit_write(key, Some(value), Some(&mut rec)));
        (result, rec.finish())
    }

    /// [`Engine::delete`], with a trace like [`Engine::put_traced`]'s.
    pub fn delete_traced(&self, key: &str) -> (io::Result<()>, Trace) {
        let mut rec = Recorder::new(&self.env, Op::Delete);
        let result =
            check_user_key(key).and_then(|()| self.commit_write(key, None, Some(&mut rec)));
        (result, rec.finish())
    }

    /// Applies a batch of puts and deletes, in order, with one log write and
    /// one fsync (#70). Per engine, a batch is atomic:
    /// - **Crash**: once this returns Ok every entry is durable; a crash before
    ///   that leaves all of them or none of them after reopen, never some.
    /// - **Readers**: a scan sees the whole batch or none of it. Separate `get`
    ///   calls can straddle a batch (there are no snapshots yet): read `a`,
    ///   the batch commits, read `b`.
    /// - A key written twice in one batch ends with its last entry.
    ///
    /// It is not a transaction: there are no reads or conditions inside a
    /// batch, so read-modify-write between batches can still race. Atomicity
    /// is per engine (one shard); a cross-shard batch is future work.
    ///
    /// Errors: `InvalidInput` (an entry over the key/value limits, or a batch
    /// whose log frame would exceed 16 MiB) means nothing was written. Any
    /// other error means the outcome is unknown until reopen, when the batch
    /// is either entirely present or entirely absent, so a retry must be
    /// idempotent. An empty batch is a no-op.
    ///
    /// The memtable takes the batch whole, so it can run past its size limit
    /// by up to one batch before the flush that follows.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// use youdaheDB::{Engine, WriteBatch};
    /// let db = Engine::open("data")?;
    /// let mut batch = WriteBatch::new();
    /// batch.put("user:1", "ada").put("user:2", "grace").delete("user:3");
    /// db.write(batch)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn write(&self, batch: WriteBatch) -> io::Result<()> {
        batch.check_user_keys()?;
        self.write_system(batch)
    }

    /// [`Engine::write`], with a trace like [`Engine::put_traced`]'s. The
    /// whole batch is one write in it; an empty batch has no steps.
    pub fn write_traced(&self, batch: WriteBatch) -> (io::Result<()>, Trace) {
        let mut rec = Recorder::new(&self.env, Op::Write);
        let result = batch
            .check_user_keys()
            .and_then(|()| batch.validate())
            .and_then(|()| self.commit_entries(batch.entries, batch.body, Some(&mut rec)));
        (result, rec.finish())
    }

    /// [`Engine::write`] without the reserved-key check, for youdaheDB's own
    /// data (documents, #127).
    pub(crate) fn write_system(&self, batch: WriteBatch) -> io::Result<()> {
        batch.validate()?;
        self.commit_entries(batch.entries, batch.body, None)
    }

    /// Writes every pair as one atomic, durable batch. See [`Engine::write`].
    pub fn put_batch(&self, pairs: &[(&str, &str)]) -> io::Result<()> {
        let mut batch = WriteBatch::new();
        for &(k, v) in pairs {
            batch.put(k, v);
        }
        self.write(batch)
    }

    /// Deletes every key as one atomic, durable batch. See [`Engine::write`].
    pub fn delete_batch(&self, keys: &[&str]) -> io::Result<()> {
        let mut batch = WriteBatch::new();
        for &k in keys {
            batch.delete(k);
        }
        self.write(batch)
    }

    /// Records a durable deletion, hiding any older value.
    pub fn delete(&self, key: &str) -> io::Result<()> {
        check_user_key(key)?;
        self.commit_write(key, None, None)
    }

    /// Locks a consistent view of all live entries for streaming.
    ///
    /// Drop the returned [`Scan`] to allow writers to proceed. See its docs for
    /// lock lifetime and reentrancy restrictions.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// let db = youdaheDB::Engine::open("data")?;
    /// {
    ///     let scan = db.scan()?;
    ///     for entry in scan.iter()? {
    ///         let (key, value) = entry?;
    ///         println!("{key} = {value}");
    ///     }
    /// } // releases the read lock before the next write
    /// db.put("key", "value")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn scan(&self) -> io::Result<Scan<'_>> {
        Ok(Scan {
            tree: self.read()?,
            selection: Selection::All,
            hide_system: true,
        })
    }

    /// Locks a view of live keys in the half-open interval `[start, end)`.
    ///
    /// `None` leaves that endpoint unbounded. Equal or reversed endpoints yield
    /// no rows. Keys use Rust string ordering without Unicode normalization.
    /// Bounds are copied, so their inputs need not outlive the returned guard.
    /// The guard holds its read lock until dropped, even for an empty range.
    /// Each table is read from the block that could hold `start`, and tables
    /// outside the range aren't opened, so a scan costs the rows it returns
    /// plus at most one block per table.
    ///
    /// ```no_run
    /// use youdaheDB::Engine;
    ///
    /// fn main() -> std::io::Result<()> {
    ///     let db = Engine::open("./data")?;
    ///     db.put("user:1", "youdahe")?;
    ///     {
    ///         let scan = db.scan_range(Some("user:"), Some("user;"))?;
    ///         for entry in scan.iter()? {
    ///             let (key, value) = entry?;
    ///             println!("{key} = {value}");
    ///         }
    ///     } // releases the read lock before the next write
    ///     db.delete("user:1")?;
    ///     Ok(())
    /// }
    /// ```
    pub fn scan_range(&self, start: Option<&str>, end: Option<&str>) -> io::Result<Scan<'_>> {
        Ok(Scan {
            tree: self.read()?,
            selection: Selection::Range {
                start: start.map(str::to_owned),
                end: end.map(str::to_owned),
            },
            hide_system: true,
        })
    }

    /// A range scan that includes reserved keys, for youdaheDB's own data.
    pub(crate) fn scan_range_system(
        &self,
        start: Option<&str>,
        end: Option<&str>,
    ) -> io::Result<Scan<'_>> {
        Ok(Scan {
            tree: self.read()?,
            selection: Selection::Range {
                start: start.map(str::to_owned),
                end: end.map(str::to_owned),
            },
            hide_system: false,
        })
    }

    /// Locks a view of live keys starting with `prefix`; an empty prefix matches all.
    ///
    /// Matching uses `str::starts_with`, without Unicode normalization. The prefix
    /// is copied. Lock lifetime, streaming, and errors follow [`Self::scan_range`].
    pub fn scan_prefix(&self, prefix: &str) -> io::Result<Scan<'_>> {
        Ok(Scan {
            tree: self.read()?,
            selection: Selection::Prefix(prefix.to_owned()),
            hide_system: true,
        })
    }

    /// Flushes the memtable (and retries one a failed flush left frozen). Leveled
    /// compaction (#10) then runs on the background compaction thread (#17).
    pub fn flush(&self) -> io::Result<()> {
        self.parts().flush_unlocked(true)
    }

    /// Writes a backup of the whole database to `dest`, a directory that is
    /// missing or empty (#48). It holds every write acknowledged before this
    /// call, and may hold some made while it runs; a batch is in it whole or
    /// not at all. Reads and writes carry on meanwhile.
    ///
    /// Tables a compaction replaces during the backup stay on disk until it
    /// ends, so the database can take up to twice its size for that long.
    /// [`crate::backup::restore`] turns a backup back into a database.
    pub fn backup(&self, dest: &str) -> io::Result<crate::backup::BackupInfo> {
        self.flush()?;
        let snapshot = self.read()?.snapshot();
        crate::backup::write(&self.env, &snapshot, std::path::Path::new(dest))
    }

    #[cfg(test)]
    pub(crate) fn snapshot_for_test(&self) -> crate::backup::Snapshot {
        self.read().unwrap().snapshot()
    }

    /// Merges every disk table into the bottom level, unthrottled. Reads and
    /// writes carry on during the merge (#17); only its start and its commit
    /// take the write lock. A background compaction in progress gives way and
    /// is retried afterwards. Tables flushed while the merge runs stay in L0,
    /// so the result is not always a single table.
    pub fn compact(&self) -> io::Result<()> {
        self.comp.manual.fetch_add(1, Ordering::Relaxed);
        let compacting = self.comp.guard();
        self.comp.manual.fetch_sub(1, Ordering::Relaxed);
        let result = (|| {
            let step = self.write_lock()?.begin_compaction(true)?;
            if let Some(Compaction::Merge(job)) = step {
                // a failed merge deletes its outputs without the write lock
                let outputs = job.write(&mut |_| Ok(()))?;
                let mut db = self.write_lock()?;
                let old = db.finish_compaction(job, Ok(outputs))?;
                let (env, dir) = db.env_and_dir();
                drop(db);
                unlink_inputs(&env, &dir, &old);
            }
            Ok(())
        })();
        drop(compacting);
        // L0 may have drained (a flush waiting on the stop), and a preempted
        // background round may have work left
        self.comp.bg.bump();
        self.comp.bg.request();
        self.bg.bump();
        result
    }

    /// Caps background compaction's merge rate, in bytes per second; 0 (the
    /// default) is unlimited. Takes effect within 100 ms, even mid-job.
    /// Throttling trades foreground latency for compaction debt: if
    /// compaction falls behind, L0 grows to its stop trigger and writes wait.
    pub fn set_compaction_rate(&self, bytes_per_sec: u64) {
        self.comp.rate.set(bytes_per_sec);
    }

    /// The compaction rate limit in bytes per second; 0 is unlimited.
    pub fn compaction_rate(&self) -> u64 {
        self.comp.rate.get()
    }

    /// Waits until the background flush and compaction threads have nothing
    /// requested or running. For tests that check what a flush or compaction
    /// did after the writes that triggered it returned.
    #[doc(hidden)]
    pub fn wait_for_background(&self) {
        let idle = |bg: &Bg| {
            let mut s = bg.state();
            while (s.requested || s.busy) && !s.exited {
                s = bg.room.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        };
        let busy = |bg: &Bg| {
            let s = bg.state();
            (s.requested || s.busy) && !s.exited
        };
        // a flush requests a compaction, and a compaction can release a
        // flush waiting on the L0 stop: settle until both are idle at once
        loop {
            idle(&self.bg);
            idle(&self.comp.bg);
            if !busy(&self.bg) && !busy(&self.comp.bg) {
                return;
            }
        }
    }

    /// Requests (single writes or whole batches) queued for the next group
    /// commit (#18), not counting a group whose fsync is running. A gauge for
    /// monitoring and tests.
    pub fn queued_requests(&self) -> usize {
        let (lock, _) = &*self.commit;
        lock.lock().unwrap_or_else(|e| e.into_inner()).pending.len()
    }

    /// Returns the current number of immutable disk tables.
    pub fn sstable_count(&self) -> io::Result<usize> {
        Ok(self.read()?.sstable_count())
    }

    /// Disk activity since open: bytes logged, flushed and compacted versus
    /// bytes stored, for measuring write and space amplification.
    pub fn stats(&self) -> io::Result<Stats> {
        Ok(self.read()?.stats())
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests;

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod benchmark;
