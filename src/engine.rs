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
/// (always at least one write). There is no wait window: a group is what
/// piled up while the previous fsync was running, so a lone writer pays
/// exactly what it did before.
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

struct Req {
    ticket: u64,
    key: String,
    // None is a delete
    value: Option<String>,
}

impl Req {
    fn bytes(&self) -> usize {
        self.key.len() + self.value.as_ref().map_or(0, String::len)
    }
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
    fn of(e: &io::Error) -> Self {
        Failure {
            kind: e.kind(),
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

    // Queues one write and returns once it is durable, or failed (#18).
    // Whichever writer finds no leader running becomes the leader: it takes
    // the front of the queue as a group, commits it under the write lock with
    // one fsync, posts every result, and keeps going until its own write is
    // done. Writers in the same group are applied in queue order, the same
    // order replay sees them in the log.
    fn commit_write(&self, key: &str, value: Option<&str>) -> io::Result<()> {
        // an oversized write fails alone instead of failing its whole group
        crate::record::check_size(key, value)?;
        let (lock, cv) = &*self.commit;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        let ticket = q.next_ticket;
        q.next_ticket += 1;
        q.pending.push_back(Req {
            ticket,
            key: key.to_string(),
            value: value.map(str::to_string),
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
            let mut bytes = 0;
            while let Some(req) = q.pending.front() {
                if !group.is_empty()
                    && (group.len() >= GROUP_MAX_WRITES || bytes + req.bytes() > GROUP_MAX_BYTES)
                {
                    break;
                }
                bytes += req.bytes();
                group.extend(q.pending.pop_front());
            }
            drop(q);

            let leader = Leader {
                commit: &self.commit,
                tickets: group.iter().map(|r| r.ticket).collect(),
                result: None,
            };
            let entries: Vec<(&str, Option<&str>)> = group
                .iter()
                .map(|r| (r.key.as_str(), r.value.as_deref()))
                .collect();
            let committed = self.write().and_then(|mut db| {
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
            let Some(job) = self.write()?.begin_flush(force)? else {
                return Ok(());
            };
            let retried_frozen = job.retry;
            let written = job.write();
            let mut db = self.write()?;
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

    fn write(&self) -> io::Result<RwLockWriteGuard<'_, LsmTree>> {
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
        self.write()?.compact()
    }

    /// Writes queued for the next group commit (#18), not counting a group
    /// whose fsync is running. A gauge for monitoring and tests.
    pub fn queued_writes(&self) -> usize {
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
