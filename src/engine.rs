use std::io;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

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
        })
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
    pub fn put(&self, key: &str, value: &str) -> io::Result<()> {
        let full = {
            let mut db = self.write()?;
            db.put_no_flush(key, value)?;
            db.memtable_full()
        };
        self.flush_if_full(full);
        Ok(())
    }

    /// Records a durable deletion, hiding any older value.
    pub fn delete(&self, key: &str) -> io::Result<()> {
        let full = {
            let mut db = self.write()?;
            db.delete_no_flush(key)?;
            db.memtable_full()
        };
        self.flush_if_full(full);
        Ok(())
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
