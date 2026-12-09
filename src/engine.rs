use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::env::EnvRef;
use crate::lsm::{LsmTree, Options, Stats};

/// A shared database: concurrent readers, one exclusive writer.
///
/// Clones share the same tree and lock. A second open of the same directory
/// fails with `io::ErrorKind::WouldBlock`, including from another process.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<RwLock<LsmTree>>,
    // One flush at a time (#12), so tables commit in the order their
    // memtables froze, and a manual compaction can't reserve table ids past a
    // flush that is still writing. Always taken before `inner`, never after.
    flush_lock: Arc<Mutex<()>>,
    // Group commit (#18): writers queue here, and one of them at a time (the
    // leader) writes everything queued as one WAL frame with one fsync, then
    // wakes the rest. Never held while taking `flush_lock` or `inner`.
    commit: Arc<(Mutex<Queue>, Condvar)>,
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
}

fn body_len(key: &str, value: Option<&str>) -> usize {
    8 + key.len() + value.map_or(0, str::len)
}

struct Done {
    result: Result<(), Failure>,
    // the group left the memtable full: every writer in it then tries the
    // flush, so all of them wait on it as before (#12's backpressure), not
    // just the leader
    full: bool,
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
    result: Option<(Result<(), Failure>, bool)>,
}

impl Leader<'_> {
    fn finish(mut self, result: Result<(), Failure>, full: bool) {
        self.result = Some((result, full));
    }
}

impl Drop for Leader<'_> {
    fn drop(&mut self) {
        let (result, full) = self.result.take().unwrap_or_else(|| {
            let panicked = Failure {
                kind: io::ErrorKind::Other,
                msg: "the write's group commit panicked".into(),
            };
            (Err(panicked), false)
        });
        let (lock, cv) = self.commit;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        for &ticket in &self.tickets {
            q.done.insert(
                ticket,
                Done {
                    result: result.clone(),
                    full,
                },
            );
        }
        q.leading = false;
        cv.notify_all();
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
}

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
        let merge = self.tree.scan_merge()?;
        Ok(match &self.selection {
            Selection::All => merge,
            Selection::Range { start, end } => merge.with_range(start.as_deref(), end.as_deref()),
            Selection::Prefix(prefix) => merge.with_prefix(prefix),
        }
        .live())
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
    pub fn open(dir: &str) -> io::Result<Self> {
        Self::open_with_env(&crate::env::std_env(), dir)
    }

    /// Like [`Engine::open`], with every file, clock and randomness call
    /// going through `env` instead of straight to the OS.
    pub fn open_with_env(env: &EnvRef, dir: &str) -> io::Result<Self> {
        let tree = LsmTree::open_with_env(env, dir, Options::default())?;
        Ok(Self {
            inner: Arc::new(RwLock::new(tree)),
            flush_lock: Arc::new(Mutex::new(())),
            commit: Arc::default(),
        })
    }

    // Queues one request and returns once it is durable, or failed (#18).
    // Whichever writer finds no leader running becomes the leader: it takes
    // the front of the queue as a group, commits it under the write lock with
    // one fsync, posts every result, and keeps going until its own request is
    // done. Requests in a group are applied in queue order, entries within a
    // request in their own order: the same order replay sees in the log.
    // The caller has validated the entries (an invalid request must fail
    // alone, not its whole group).
    fn commit_entries(
        &self,
        entries: Vec<(String, Option<String>)>,
        body: usize,
    ) -> io::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let (lock, cv) = &*self.commit;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        let ticket = q.next_ticket;
        q.next_ticket += 1;
        q.pending.push_back(Req {
            ticket,
            entries,
            body,
        });
        loop {
            if let Some(done) = q.done.remove(&ticket) {
                drop(q);
                // every writer whose group filled the memtable tries the flush,
                // after releasing everything; one runs it and the rest wait on
                // flush_lock. The write itself is already durable.
                self.flush_if_full(done.full);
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

            let leader = Leader {
                commit: &self.commit,
                tickets: group.iter().map(|r| r.ticket).collect(),
                result: None,
            };
            // after the guard exists, so a trip fails the group instead of
            // leaving `leading` set and every writer waiting forever
            debug_assert!(g_body <= crate::record::MAX_BATCH_BODY);
            let entries: Vec<(&str, Option<&str>)> = group
                .iter()
                .flat_map(|r| r.entries.iter())
                .map(|(k, v)| (k.as_str(), v.as_deref()))
                .collect();
            let committed = self.write_lock().and_then(|mut db| {
                db.commit_group(&entries)?;
                Ok(db.memtable_full())
            });
            match committed {
                Ok(full) => leader.finish(Ok(()), full),
                Err(e) => leader.finish(Err(Failure::of(&e)), false),
            }
            q = lock.lock().unwrap_or_else(|e| e.into_inner());
        }
    }

    fn commit_write(&self, key: &str, value: Option<&str>) -> io::Result<()> {
        // an oversized write fails alone instead of failing its whole group
        crate::record::check_size(key, value)?;
        let body = body_len(key, value);
        self.commit_entries(vec![(key.to_string(), value.map(str::to_string))], body)
    }

    // a panic mid-flush leaves nothing inconsistent behind the lock (the
    // frozen memtable stays and is retried), so poisoning is ignored
    fn flush_guard(&self) -> MutexGuard<'_, ()> {
        self.flush_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    // Flushes without holding the write lock while the table file is written:
    // other threads keep reading, and writing into the fresh memtable, until
    // the short commit at the end (#12). Without `force`, only a full
    // memtable is flushed.
    fn flush_unlocked(&self, force: bool) -> io::Result<()> {
        let _flushing = self.flush_guard();
        // Forced: at most two passes, one for a memtable an earlier failed
        // flush left frozen and one for the memtable as it was when this call
        // started. Looping until the memtable is empty would never end while
        // other threads keep writing.
        let passes = if force { 2 } else { 1 };
        for _ in 0..passes {
            let Some(job) = self.write_lock()?.begin_flush(force)? else {
                return Ok(());
            };
            let retried_frozen = job.retry;
            let written = job.write();
            let mut db = self.write_lock()?;
            db.finish_flush(job, written)?;
            db.auto_compact();
            if !retried_frozen {
                return Ok(());
            }
        }
        Ok(())
    }

    // the write is durable before this runs, so a failed flush is logged, not
    // returned: the data is safe in the wal, and writes stop with an error
    // once the next memtable fills too
    fn flush_if_full(&self, full: bool) {
        if full {
            if let Err(e) = self.flush_unlocked(false) {
                eprintln!("flush failed, will retry on the next flush or reopen: {e}");
            }
        }
    }

    fn read(&self) -> io::Result<RwLockReadGuard<'_, LsmTree>> {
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

    fn write_lock(&self) -> io::Result<RwLockWriteGuard<'_, LsmTree>> {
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

    /// Reads the newest value, or `None` for a missing or deleted key.
    pub fn get(&self, key: &str) -> io::Result<Option<String>> {
        self.read()?.get(key)
    }

    /// Writes durably before returning. If this write fills the memtable, this
    /// call also flushes it, but without blocking other readers and writers
    /// while the table file is written (#12).
    /// An I/O error does not guarantee that the write was rolled back.
    ///
    /// Concurrent writers share fsyncs (#18): writes that arrive while one
    /// fsync is running are written together and synced once, and each call
    /// still returns only after its own write is on disk.
    pub fn put(&self, key: &str, value: &str) -> io::Result<()> {
        self.commit_write(key, Some(value))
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
        batch.validate()?;
        self.commit_entries(batch.entries, batch.body)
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
        self.commit_write(key, None)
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
        })
    }

    /// Locks a view of live keys in the half-open interval `[start, end)`.
    ///
    /// `None` leaves that endpoint unbounded. Equal or reversed endpoints yield
    /// no rows. Keys use Rust string ordering without Unicode normalization.
    /// Bounds are copied, so their inputs need not outlive the returned guard.
    /// The guard holds its read lock until dropped, even for an empty range.
    /// Iteration streams from the beginning of each source rather than seeking;
    /// errors below the lower bound can therefore also be returned.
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
        })
    }

    /// Flushes the memtable (and retries one a failed flush left frozen), then
    /// runs leveled compaction (#10) if a level is over target.
    pub fn flush(&self) -> io::Result<()> {
        self.flush_unlocked(true)
    }

    /// Merges every disk table into the bottom level, holding the write lock
    /// throughout. Reads and writes wait for the whole merge; background
    /// compaction is #17.
    pub fn compact(&self) -> io::Result<()> {
        let _flushing = self.flush_guard();
        self.write_lock()?.compact()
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
