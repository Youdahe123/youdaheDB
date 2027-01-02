use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::backup::{Pins, Snapshot, SnapshotTable};
use crate::env::{tmp_path, EnvLock, EnvRef};
use crate::log::log_warn;
use crate::manifest::{self, Edit, Manifest, Version, MANIFEST_NAME, MAX_LEVEL};
use crate::memtable::{Lookup, MemTable};
use crate::merge::{memtable_source, memtable_source_from, EntryIter, MergeIter};
use crate::sstable::{SSTable, TMP_SUFFIX};
use crate::trace::{NoTrace, Outcome, Step, Tracer};
use crate::wal::Wal;

/// The single log file written before WAL segments existed (#9). Replayed
/// first if present, and deleted by the first flush that commits.
const LEGACY_WAL: &str = "data.wal";

/// A segment is rotated once it holds this many bytes. Small under test so
/// the boundaries get crossed.
#[cfg(not(test))]
const SEGMENT_MAX: u64 = 1024 * 1024;
#[cfg(test)]
const SEGMENT_MAX: u64 = 4096;

fn segment_name(seq: u64) -> String {
    format!("wal-{seq:06}.log")
}

fn segment_seq(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    name.strip_prefix("wal-")?
        .strip_suffix(".log")?
        .parse()
        .ok()
}

fn utf8(path: &Path) -> io::Result<&str> {
    path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "data directory is not valid utf-8",
        )
    })
}

// zero padded so a lexicographic sort matches a numeric one
pub(crate) fn sst_name(id: u64) -> String {
    format!("sst-{id:06}.sst")
}

// the counter has to survive a restart, so it is recovered from the highest
// filename on disk rather than started from zero - otherwise the first flush
// after reopening overwrites an existing table
fn sst_id(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let digits = name.strip_prefix("sst-")?.strip_suffix(".sst")?;
    digits.parse().ok()
}

fn is_tmp_table(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("sst-") && name.ends_with(TMP_SUFFIX))
}

// a copy of a log that never replaced it
fn is_tmp_log(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "tmp") && {
        let log = path.with_extension("");
        segment_seq(&log).is_some() || log.file_name().is_some_and(|n| n == LEGACY_WAL)
    }
}

/// Leveled compaction settings (#10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// L0 is merged into L1 once it holds this many tables.
    pub l0_trigger: usize,
    /// Size target for L1; each deeper level is `level_multiplier` times the
    /// one above. The bottom level (L3) has no target.
    pub level_base: u64,
    pub level_multiplier: u64,
    /// Compaction output is cut into tables of about this many bytes.
    pub table_target: u64,
    /// Flushes wait while L0 holds this many tables, until compaction
    /// catches up (#17); writers then wait for room. Kept above l0_trigger.
    pub l0_stop: usize,
    /// The memtable is frozen and flushed once its keys and values reach
    /// this many bytes (#22). Used from open on, WAL replay included.
    pub memtable_size: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            l0_trigger: 4,
            level_base: 10 * 1024 * 1024,
            level_multiplier: 10,
            table_target: 2 * 1024 * 1024,
            l0_stop: 12,
            memtable_size: crate::memtable::DEFAULT_SIZE,
        }
    }
}

impl Options {
    fn level_target(&self, level: u8) -> Option<u64> {
        match level {
            0 => None,
            l if l >= MAX_LEVEL => None,
            l => Some(
                self.level_base
                    .saturating_mul(self.level_multiplier.saturating_pow(l as u32 - 1)),
            ),
        }
    }
}

/// A memtable that has stopped taking writes and is waiting to be written out
/// (#12). Everything in it is in WAL segments older than `log`.
struct Frozen {
    mem: Arc<MemTable>,
    log: u64,
}

/// One flush, split so the slow part (writing the file) can run without the
/// engine's lock: `begin_flush` under the lock, `write` without it,
/// `finish_flush` under it again.
pub(crate) struct FlushJob {
    // true when this flushes a memtable an earlier flush left frozen
    pub(crate) retry: bool,
    id: u64,
    env: EnvRef,
    path: PathBuf,
    mem: Arc<MemTable>,
    log: u64,
}

impl FlushJob {
    /// Writes the frozen memtable to its table file. Needs no lock: the
    /// frozen memtable is never modified again.
    pub(crate) fn write(&self) -> io::Result<SSTable> {
        SSTable::flush_from_memtable(&self.env, &self.mem, &self.path)
    }
}

/// Automatic compaction runs at most this many jobs per round, a guard
/// against a picker bug spinning forever.
pub(crate) const COMPACTION_JOBS_PER_RUN: usize = 16;

/// What `begin_compaction` started.
pub(crate) enum Compaction {
    /// a trivial move, already committed
    Moved,
    /// a merge to run with `write`, then `finish_compaction`
    Merge(CompactionJob),
}

/// A compaction between `begin_compaction` and `finish_compaction` (#17).
/// Its merge runs without the engine's lock: it holds its inputs, and the
/// output ids are reserved. Dropped uncommitted (failed, cancelled, a
/// panic), it deletes every output it may have started.
pub(crate) struct CompactionJob {
    inputs: Vec<(usize, u64)>,
    picked: Vec<Arc<SSTable>>,
    out: u8,
    lo_id: u64,
    hi_id: u64,
    keep_tombstones: bool,
    target: u64,
    manual: bool,
    env: EnvRef,
    dir: PathBuf,
    committed: bool,
}

impl CompactionJob {
    /// Step 2, without the lock: merges the inputs into new tables.
    /// `charge` is called with each entry's size before it is written (the
    /// rate limiter); an error from it stops the merge.
    pub(crate) fn write(
        &self,
        charge: &mut dyn FnMut(u64) -> io::Result<()>,
    ) -> io::Result<Vec<Table>> {
        let mut sources: Vec<EntryIter> = Vec::with_capacity(self.picked.len());
        for table in &self.picked {
            sources.push(Box::new(table.iter_entries()?));
        }
        let keep = self.keep_tombstones;
        // charged before tombstones are dropped, so a merge over a mass delete
        // is still rate-limited and still sees a cancel
        let mut merged = MergeIter::new(sources)
            .map(|e| {
                let (k, v) = e?;
                // record framing is 8 bytes (two lengths) per entry
                let bytes = 8 + k.len() + v.as_ref().map_or(0, String::len);
                charge(bytes as u64)?;
                Ok((k, v))
            })
            .filter(|e| keep || !matches!(e, Ok((_, None))))
            .peekable();
        let mut outputs: Vec<Table> = Vec::new();
        while merged.peek().is_some() {
            let id = self.lo_id + outputs.len() as u64;
            if id >= self.hi_id {
                return Err(io::Error::other(
                    "compaction wrote more tables than it reserved",
                ));
            }
            let sst = SSTable::write_run(
                &self.env,
                &mut merged,
                &self.dir.join(sst_name(id)),
                self.target,
            )?;
            outputs.push(Table {
                id,
                sst: Arc::new(sst),
            });
        }
        Ok(outputs)
    }
}

impl Drop for CompactionJob {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for id in self.lo_id..self.hi_id {
            let path = self.dir.join(sst_name(id));
            let mut tmp = path.clone().into_os_string();
            tmp.push(TMP_SUFFIX);
            let _ = self.env.remove_file(&path);
            let _ = self.env.remove_file(&PathBuf::from(tmp));
        }
        let _ = self.env.sync_dir(&self.dir.join(MANIFEST_NAME));
    }
}

/// Deletes a committed compaction's inputs (#17: after the write lock is
/// released). A failure only leaves garbage for open to delete.
pub(crate) fn unlink_inputs(env: &EnvRef, dir: &Path, paths: &[PathBuf]) {
    for path in paths {
        if let Err(e) = env.remove_file(path) {
            log_warn!(
                env,
                "compaction: {} left for startup to delete: {e}",
                path.display()
            );
        }
    }
    if let Err(e) = env.sync_dir(&dir.join(MANIFEST_NAME)) {
        log_warn!(env, "compaction: directory sync after unlink failed: {e}");
    }
}

/// A live table and its id.
pub(crate) struct Table {
    id: u64,
    // shared with a compaction reading it without the lock (#17)
    sst: Arc<SSTable>,
}

// smallest and largest key across tables, skipping empty ones
fn key_range<'a>(tables: impl Iterator<Item = &'a SSTable>) -> Option<(String, String)> {
    let mut range: Option<(&str, &str)> = None;
    for t in tables {
        if let (Some(a), Some(b)) = (t.smallest(), t.largest()) {
            range = Some(match range {
                None => (a, b),
                Some((lo, hi)) => (lo.min(a), hi.max(b)),
            });
        }
    }
    range.map(|(lo, hi)| (lo.to_string(), hi.to_string()))
}

// whether a table's key range touches [lo, hi]; an empty table touches nothing
fn overlaps(t: &SSTable, lo: &str, hi: &str) -> bool {
    match (t.smallest(), t.largest()) {
        (Some(a), Some(b)) => a <= hi && b >= lo,
        _ => false,
    }
}

// Sorts opened tables into levels: L0 newest id first, L1+ by smallest key.
// Refuses an L1+ level whose tables overlap or include an empty table: there
// the level's single-table lookup would miss a key, and there is no safe way
// to repair it (moving tables into L0 would order them by id, which is not
// version order for compaction output).
pub(crate) fn build_levels(
    tables: Vec<(u64, u8, SSTable)>,
    dir: &Path,
) -> io::Result<Vec<Vec<Table>>> {
    let mut levels: Vec<Vec<Table>> = (0..=MAX_LEVEL).map(|_| Vec::new()).collect();
    for (id, level, sst) in tables {
        levels[level as usize].push(Table {
            id,
            sst: Arc::new(sst),
        });
    }
    levels[0].sort_unstable_by_key(|t| std::cmp::Reverse(t.id));
    for (n, level) in levels.iter_mut().enumerate().skip(1) {
        if let Some(t) = level.iter().find(|t| t.sst.smallest().is_none()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{}: empty table at level {n}",
                    dir.join(sst_name(t.id)).display()
                ),
            ));
        }
        level.sort_by(|a, b| a.sst.smallest().cmp(&b.sst.smallest()));
        check_level(level, n, dir)?;
    }
    Ok(levels)
}

// no two tables in an L1+ level may overlap
fn check_level(level: &[Table], n: usize, dir: &Path) -> io::Result<()> {
    for pair in level.windows(2) {
        if pair[0].sst.largest() >= pair[1].sst.smallest() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "manifest: tables {} and {} overlap at level {n}",
                    dir.join(sst_name(pair[0].id)).display(),
                    dir.join(sst_name(pair[1].id)).display()
                ),
            ));
        }
    }
    Ok(())
}

/// Disk activity since the engine was opened, for measuring write and space
/// amplification. Logical bytes are what callers asked to store; the rest is
/// what the engine actually wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// key + value bytes passed to put and delete
    pub logical_bytes: u64,
    /// bytes appended to the write-ahead log
    pub wal_bytes: u64,
    /// bytes written to SSTables by flushes
    pub flush_bytes: u64,
    /// bytes written to SSTables by compactions
    pub compaction_bytes: u64,
    pub flushes: u64,
    pub compactions: u64,
    /// size of the SSTables live right now
    pub sstable_bytes: u64,
    /// memory held by the live SSTables' sparse indexes (#6)
    pub index_memory_bytes: u64,
}

impl Stats {
    /// Bytes written to disk per logical byte stored.
    pub fn write_amplification(&self) -> f64 {
        let disk = self.wal_bytes + self.flush_bytes + self.compaction_bytes;
        disk as f64 / self.logical_bytes.max(1) as f64
    }
}

pub struct LsmTree {
    env: EnvRef,
    dir: PathBuf,
    stats: Stats,
    wal: Wal,
    // sequence number of the segment `wal` writes to
    wal_seq: u64,
    // bytes written to segments already rotated away, for Stats
    retired_wal_bytes: u64,
    manifest: Manifest,
    memtable: MemTable,
    // at most one: flushes run one at a time (#12)
    frozen: Option<Frozen>,
    // set when a flush fails; cleared by the next one that commits. While it
    // is set, writes are refused once the memtable is full again, rather than
    // growing memory without bound (RocksDB stops writes on a background
    // error the same way).
    flush_error: Option<String>,
    // levels[0] is L0, newest id first (its tables may overlap); levels[1..]
    // are L1..L3, each sorted by smallest key with no two tables overlapping.
    // Version order is "memtable, then L0 newest first, then L1, L2, L3", never
    // table id alone: a compaction output has a higher id than newer data that
    // is still in L0.
    levels: Vec<Vec<Table>>,
    opts: Options,
    // set when an automatic compaction fails: retrying on every flush would
    // rewrite (and, on a full disk, fail) the same inputs again and again.
    // Cleared by reopening; a manual compact() still runs.
    compaction_paused: bool,
    next_id: u64,
    // tables a backup is copying: a compaction doesn't delete them (#48)
    pins: Arc<Pins>,
    // Keep the OS lock until after the WAL and tables have been dropped.
    // Never unlink LOCK: a new inode would allow two independent owners.
    _directory_lock: Box<dyn EnvLock>,
}

impl LsmTree {
    #[cfg(test)]
    pub fn open(dir: &str) -> io::Result<LsmTree> {
        Self::open_with(dir, Options::default())
    }

    /// The settings in force, after open's clamps.
    #[cfg(test)]
    pub(crate) fn options(&self) -> Options {
        self.opts
    }

    #[cfg(test)]
    pub fn open_with(dir: &str, opts: Options) -> io::Result<LsmTree> {
        Self::open_with_env(&crate::env::std_env(), dir, opts)
    }

    /// Opens `dir` with every file, clock and randomness call going through
    /// `env`, so a simulated environment can stand in for the OS (#71).
    pub fn open_with_env(env: &EnvRef, dir: &str, opts: Options) -> io::Result<LsmTree> {
        let dir = PathBuf::from(dir);
        env.create_dir_all(&dir)?;

        // Acquire ownership before reading recovery state or opening the WAL.
        // The OS releases the lock on close or process death; the file remains.
        let directory_lock = env.lock_file(&dir.join("LOCK")).map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("database directory is already open: {}", dir.display()),
                )
            } else {
                error
            }
        })?;

        // Startup reads and checks everything before it writes anything, so
        // an open that fails partway leaves the directory exactly as it was.
        let mut on_disk = Vec::new();
        let mut leftovers = Vec::new();
        let mut segments = Vec::new();
        for path in env.read_dir(&dir)? {
            if is_tmp_table(&path) || is_tmp_log(&path) {
                leftovers.push(path);
            } else if let Some(id) = sst_id(&path) {
                on_disk.push(id);
            } else if let Some(seq) = segment_seq(&path) {
                segments.push(seq);
            }
        }
        segments.sort_unstable();
        let highest_next = on_disk.iter().max().map_or(0, |highest| highest + 1);

        // The manifest, not the listing, says which tables are live (#8).
        // No manifest means a new directory or one written before it existed;
        // there every table on disk was installed by an atomic rename, so the
        // listing is the live set, and it becomes the first manifest.
        let manifest = Manifest::open(env, &dir)?;
        if manifest.is_none() && env.exists(&dir.join(crate::backup::BACKUP_NAME)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is a backup, not a database: restore it to another directory",
                    dir.display()
                ),
            ));
        }
        let version = match &manifest {
            Some(manifest) => manifest.version().clone(),
            None => Version {
                live: on_disk.iter().map(|&id| (id, 0)).collect(),
                next: highest_next,
                log: 0,
                reserved: None,
            },
        };

        let mut tables = Vec::new();
        for (id, level) in version.tables() {
            let path = dir.join(sst_name(id));
            let table = SSTable::open(env, &path).map_err(|e| match manifest {
                Some(_) => io::Error::new(
                    e.kind(),
                    format!(
                        "manifest lists {}, which can't be opened: {e}",
                        path.display()
                    ),
                ),
                None => e,
            })?;
            tables.push((id, level, table));
        }

        // Tables on disk that the manifest doesn't list. Every one was fully
        // written and fsynced before its atomic rename, so:
        // - below `next`, a committed compaction removed it: garbage.
        //   That includes a compaction's output whose commit never landed:
        //   its ids were reserved (`rsv`) before it was written (#10).
        // - at or past `next`, its commit never landed, and only a flush
        //   writes there: data still in the wal, adopted into L0 as the
        //   newest table. Or a committed edit lost to bit rot in the
        //   manifest's last record, which looks the same as a torn tail. In
        //   both cases adopting it reads correctly, and deleting it could lose
        //   a committed table, so it is adopted. One that won't open can only
        //   be disk damage (it was fsynced before its rename), and running
        //   without it could bring older values back, so open refuses.
        let mut garbage = Vec::new();
        let mut adopted = Vec::new();
        for &id in &on_disk {
            if version.live.contains_key(&id) {
                continue;
            }
            if id < version.next {
                garbage.push(id);
                continue;
            }
            match SSTable::open(env, &dir.join(sst_name(id))) {
                Ok(table) => {
                    adopted.push(id);
                    tables.push((id, 0, table));
                }
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!(
                            "{} is newer than the manifest knows of and can't be opened \
                             (move it aside to open without it): {e}",
                            dir.join(sst_name(id)).display()
                        ),
                    ))
                }
            }
        }
        adopted.sort_unstable();
        let levels = build_levels(tables, &dir)?;

        // Rebuild whatever was in the memtable when the process died: every
        // segment the manifest still needs, oldest first. Segments below
        // `log` were made obsolete by a committed flush. Only the newest file
        // may end in a torn tail.
        let (obsolete, live_segments): (Vec<u64>, Vec<u64>) =
            segments.iter().partition(|&&seq| seq < version.log);
        let legacy = dir.join(LEGACY_WAL);
        let legacy_live = version.log == 0 && env.exists(&legacy);
        let mut logs: Vec<PathBuf> = Vec::new();
        if legacy_live {
            logs.push(legacy.clone());
        }
        logs.extend(live_segments.iter().map(|&seq| dir.join(segment_name(seq))));
        let mut memtable = MemTable::with_capacity(opts.memtable_size.max(1));
        let mut newest_log = Vec::new();
        for (i, path) in logs.iter().enumerate() {
            let (entries, good) = Wal::read_segment(env, utf8(path)?, i + 1 == logs.len())?;
            newest_log = good;
            for entry in entries {
                match entry.value {
                    Some(value) => memtable.put(entry.key, value),
                    None => memtable.delete(&entry.key),
                }
            }
        }
        // Keep appending to the newest live segment while it has room (its
        // torn tail, if any, is cut off below); a fresh one otherwise. A new
        // segment per open would pile up files on a database that restarts
        // often without flushing.
        let wal_seq = match live_segments.last() {
            Some(&last) if (newest_log.len() as u64) < SEGMENT_MAX => last,
            Some(&last) => last + 1,
            None => segments.last().map_or(0, |last| last + 1).max(version.log),
        };

        // The last process may have been killed before its fsyncs. What it
        // wrote reads back from the OS's cache, but a power loss would still
        // take it away: a log's records, or the name of a log or table made
        // just before the kill. So make all of it durable before anything is
        // built on it. (The manifest's own edits are, by compact_log below.)
        // The newest log is written again, because its last fsync may have
        // failed rather than never run, and then syncing it isn't enough.
        if let Some((newest, older)) = logs.split_last() {
            for path in older {
                env.open_rw(path)?.sync_all()?;
            }
            Wal::replace_newest(env, utf8(newest)?, &newest_log)?;
        }
        env.sync_dir(&dir.join(MANIFEST_NAME))?;

        // Everything checked out; now write. A .tmp table is a flush that
        // never finished (its data is still in the wal) and a MANIFEST.tmp is
        // a rewrite that never renamed.
        let mut manifest = match manifest {
            Some(mut manifest) => {
                manifest.repair_tail()?;
                manifest
            }
            None => Manifest::create(env, &dir, version.clone())?,
        };
        // before the edit below: the last one's fsync may have failed too, and
        // an edit after one that then vanishes would make both unreadable
        manifest.compact_log()?;
        if let Some(&newest) = adopted.last() {
            log_warn!(env, "manifest: adopting uncommitted tables {adopted:?}");
            manifest.append(&Edit {
                add: adopted.iter().map(|&id| (id, 0)).collect(),
                del: vec![],
                next: newest + 1,
                log: None,
                rsv: None,
            })?;
        }

        let mut removed = manifest::remove_tmp(env, &dir)?;
        // the newest log's copy went to the same name, and has been renamed
        let reused = logs.last().map(|path| tmp_path(path));
        for path in leftovers
            .iter()
            .filter(|&path| Some(path) != reused.as_ref())
        {
            env.remove_file(path)?;
            removed = true;
        }
        for &id in &garbage {
            env.remove_file(&dir.join(sst_name(id)))?;
            removed = true;
        }
        for &seq in &obsolete {
            env.remove_file(&dir.join(segment_name(seq)))?;
            removed = true;
        }
        if !legacy_live && env.exists(&legacy) {
            env.remove_file(&legacy)?;
            removed = true;
        }
        if removed {
            env.sync_dir(&dir.join(MANIFEST_NAME))?;
        }
        let next_id = manifest.version().next.max(highest_next);

        Ok(LsmTree {
            env: env.clone(),
            wal: Wal::open(env, utf8(&dir.join(segment_name(wal_seq)))?)?,
            wal_seq,
            retired_wal_bytes: 0,
            manifest,
            stats: Stats::default(),
            dir,
            memtable,
            frozen: None,
            flush_error: None,
            levels,
            opts: Options {
                l0_trigger: opts.l0_trigger.max(1),
                level_multiplier: opts.level_multiplier.max(2),
                table_target: opts.table_target.max(1),
                l0_stop: opts.l0_stop.max(opts.l0_trigger.max(1).saturating_add(1)),
                memtable_size: opts.memtable_size.max(1),
                ..opts
            },
            compaction_paused: false,
            next_id,
            pins: Arc::default(),
            _directory_lock: directory_lock,
        })
    }

    // the wal write returns only after sync_all, so reaching the memtable line
    // means the record is already on disk. A crash between them would lose a
    // write that was already acknowledged.
    // Starts a new segment for the writes that follow. The old one stays until
    // a flush commits past it.
    fn rotate_wal(&mut self) -> io::Result<()> {
        // a poisoned segment may end in a partial record; stay on it so it
        // remains the newest, where replay can cut that tail off
        if self.wal.is_poisoned() {
            return Err(io::Error::other(
                "the log failed an earlier write; reopen the database",
            ));
        }
        let path = self.dir.join(segment_name(self.wal_seq + 1));
        let wal = self.wal.next(utf8(&path)?)?;
        self.retired_wal_bytes += self.wal.bytes_written();
        self.wal = wal;
        self.wal_seq += 1;
        Ok(())
    }

    // rotate before the write, not after, so a failed rotation is a failed
    // write rather than an acked one followed by an error
    // A segment from before #18 is never appended to: the first write after
    // open starts a fresh one, so a file never mixes log formats.
    fn rotate_if_full<T: Tracer>(&mut self, tracer: &mut T) -> io::Result<()> {
        if self.wal.len() >= SEGMENT_MAX || self.wal.is_legacy() {
            let began = tracer.now();
            let rotated = self.rotate_wal();
            tracer.step(began, || Step::WalRotate {
                ok: rotated.is_ok(),
            });
            rotated?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn put(&mut self, key: &str, value: &str) -> io::Result<()> {
        self.put_no_flush(key, value)?;
        self.flush_if_full()
    }

    // tombstones are writes too, so this can fill the memtable as well
    #[cfg(test)]
    pub fn delete(&mut self, key: &str) -> io::Result<()> {
        self.delete_no_flush(key)?;
        self.flush_if_full()
    }

    /// A durable put that leaves flushing to the caller (the engine flushes
    /// without holding its lock, #12).
    #[cfg(test)]
    pub(crate) fn put_no_flush(&mut self, key: &str, value: &str) -> io::Result<()> {
        self.commit_group(&[(key, Some(value))], &mut NoTrace)
    }

    #[cfg(test)]
    pub(crate) fn delete_no_flush(&mut self, key: &str) -> io::Result<()> {
        self.commit_group(&[(key, None)], &mut NoTrace)
    }

    /// Makes a group of writes durable with one WAL frame and one fsync, then
    /// applies them to the memtable in order (#18). None is a delete. All or
    /// nothing: on error none of them reached the memtable. The caller holds
    /// the write lock throughout, so a flush can't freeze the memtable between
    /// the log write and the memtable insert (the segment holding the group
    /// could otherwise be deleted while the writes live only in memory).
    pub(crate) fn commit_group<T: Tracer>(
        &mut self,
        entries: &[(&str, Option<&str>)],
        tracer: &mut T,
    ) -> io::Result<()> {
        self.refuse_if_stalled()?;
        self.rotate_if_full(tracer)?;
        self.wal.append_batch(entries, tracer)?;
        for &(key, value) in entries {
            self.stats.logical_bytes += (key.len() + value.map_or(0, str::len)) as u64;
            match value {
                Some(value) => self.memtable.put(key.to_string(), value.to_string()),
                None => self.memtable.delete(key),
            }
        }
        Ok(())
    }

    // a flush failed and the memtable has filled again: refuse the write
    // rather than grow memory without bound. A successful flush() clears it.
    fn refuse_if_stalled(&self) -> io::Result<()> {
        match &self.flush_error {
            Some(e) if self.memtable.is_full() => Err(io::Error::other(format!(
                "writes stopped: an earlier flush failed ({e}); flush to retry, or reopen if the manifest failed"
            ))),
            _ => Ok(()),
        }
    }

    /// Shrinks the memtable's size limit so tests cross flushes quickly.
    #[cfg(test)]
    pub(crate) fn set_memtable_capacity(&mut self, bytes: usize) {
        let mut fresh = MemTable::with_capacity(bytes);
        for (k, v) in self.memtable.iter() {
            match v {
                Some(v) => fresh.put(k.clone(), v.clone()),
                None => fresh.delete(k),
            }
        }
        self.memtable = fresh;
    }

    pub(crate) fn memtable_full(&self) -> bool {
        self.memtable.is_full()
    }

    /// A flush failed and hasn't succeeded since (#16: the room check fails
    /// writers instead of waiting on a flush that keeps failing).
    pub(crate) fn flush_failed(&self) -> bool {
        self.flush_error.is_some()
    }

    /// A memtable is frozen, waiting for (or retrying) its flush.
    pub(crate) fn has_frozen(&self) -> bool {
        self.frozen.is_some()
    }

    /// Records a flush failure that didn't come back as an error (a panic on
    /// the background flush thread).
    pub(crate) fn set_flush_error(&mut self, msg: String) {
        self.flush_error = Some(msg);
    }

    pub fn get(&self, key: &str) -> io::Result<Option<String>> {
        self.get_with(key, &mut NoTrace)
    }

    // Deleted has to stop the search. Falling through to an older layer that
    // still holds the key brings the deleted value back.
    pub(crate) fn get_with<T: Tracer>(
        &self,
        key: &str,
        tracer: &mut T,
    ) -> io::Result<Option<String>> {
        let frozen = self.frozen.iter().map(|f| (true, &*f.mem));
        for (frozen, mem) in std::iter::once((false, &self.memtable)).chain(frozen) {
            let began = tracer.now();
            let found = Ok(mem.get(key));
            tracer.step(began, || Step::Memtable {
                frozen,
                outcome: Outcome::of::<io::Error>(&found),
            });
            match found? {
                Lookup::Found(value) => return Ok(Some(value)),
                Lookup::Deleted => return Ok(None),
                Lookup::NotFound => {}
            }
        }

        // L0 tables may overlap: every one, newest first. Below that at most
        // one table per level can hold the key.
        for (level, tables) in (0u8..).zip(&self.levels) {
            let candidates = if level == 0 {
                &tables[..]
            } else {
                let began = tracer.now();
                let i = tables.partition_point(|t| t.sst.largest().is_some_and(|b| b < key));
                match tables.get(i) {
                    Some(t) if t.sst.smallest().is_some_and(|a| a <= key) => &tables[i..=i],
                    _ => {
                        if !tables.is_empty() {
                            tracer.step(began, || Step::LevelSkip { level });
                        }
                        continue;
                    }
                }
            };
            for table in candidates {
                match table.sst.get_with(key, level, table.id, tracer)? {
                    Lookup::Found(value) => return Ok(Some(value)),
                    Lookup::Deleted => return Ok(None),
                    Lookup::NotFound => {}
                }
            }
        }

        Ok(None)
    }

    // every live table in version order: L0 newest first, then L1, L2, L3
    fn tables(&self) -> impl Iterator<Item = &Table> {
        self.levels.iter().flatten()
    }

    /// Sources in version order; callers select bounds before hiding tombstones.
    pub(crate) fn scan_merge(&self) -> io::Result<MergeIter<'_>> {
        let mut sources: Vec<EntryIter> = Vec::with_capacity(self.sstable_count() + 1);
        sources.push(memtable_source(&self.memtable));
        if let Some(f) = &self.frozen {
            sources.push(memtable_source(&f.mem));
        }
        for table in self.tables() {
            sources.push(Box::new(table.sst.iter_entries()?));
        }
        Ok(MergeIter::new(sources))
    }

    /// [`Self::scan_merge`] for a scan that starts at `start`: every source
    /// begins at the block or entry that could hold it, and a table is opened
    /// only if `overlaps(smallest, largest)` says its key range can hold keys
    /// in the scan. A paged scan then reads each page's keys, not every key
    /// before them. The caller still applies the bounds to the merge.
    pub(crate) fn scan_merge_within(
        &self,
        start: Option<&str>,
        overlaps: &dyn Fn(&str, &str) -> bool,
    ) -> io::Result<MergeIter<'_>> {
        let mut sources: Vec<EntryIter> = Vec::with_capacity(self.sstable_count() + 1);
        sources.push(memtable_source_from(&self.memtable, start));
        if let Some(f) = &self.frozen {
            sources.push(memtable_source_from(&f.mem, start));
        }
        for table in self.tables() {
            let (Some(lo), Some(hi)) = (table.sst.smallest(), table.sst.largest()) else {
                continue; // empty
            };
            if overlaps(lo, hi) {
                sources.push(Box::new(table.sst.iter_from(start)?));
            }
        }
        Ok(MergeIter::new(sources))
    }

    /// Writes the memtable out as a new SSTable, then drops the log segments
    /// it covered. Everything inline, for single-threaded use and tests; the
    /// engine runs the same three steps with the file write outside its lock
    /// (#12).
    #[cfg(test)]
    pub fn flush(&mut self) -> io::Result<()> {
        // at most twice: a frozen memtable left by a failed flush, then the
        // active one
        while let Some(job) = self.begin_flush(true)? {
            let written = job.write();
            self.finish_flush(job, written)?;
        }
        Ok(())
    }

    /// Step 1, under the lock and fast: freeze the memtable and start a fresh
    /// one. Returns the job, or None if there is nothing to flush. Without
    /// `force`, only a full memtable is flushed (a thread that queued behind
    /// another flush must not write out a nearly empty table), and a frozen
    /// memtable left by a failed flush is not retried on every write.
    pub(crate) fn begin_flush(&mut self, force: bool) -> io::Result<Option<FlushJob>> {
        // a poisoned manifest refuses every append until reopen: writing a
        // table that can never commit would only leave files behind
        if self.manifest.is_poisoned() {
            let e = io::Error::other("manifest write failed earlier; reopen the database");
            self.flush_error = Some(e.to_string());
            return Err(e);
        }
        let retry = self.frozen.is_some();
        if retry {
            if !force && self.flush_error.is_some() {
                return Ok(None);
            }
        } else {
            if self.memtable.is_empty() || (!force && !self.memtable.is_full()) {
                return Ok(None);
            }
            // A fresh segment first, so `log` can name it: everything older
            // is in the frozen memtable. Puts that rotate during the write
            // only move past it.
            if let Err(e) = self.rotate_wal() {
                self.flush_error = Some(e.to_string());
                return Err(e);
            }
            let fresh = self.memtable.empty_like();
            let mem = Arc::new(std::mem::replace(&mut self.memtable, fresh));
            self.frozen = Some(Frozen {
                mem,
                log: self.wal_seq,
            });
        }
        let frozen = self.frozen.as_ref().expect("frozen set above");
        let id = self.next_id;
        self.next_id += 1;
        Ok(Some(FlushJob {
            retry,
            id,
            env: self.env.clone(),
            path: self.dir.join(sst_name(id)),
            mem: Arc::clone(&frozen.mem),
            log: frozen.log,
        }))
    }

    /// Step 3, under the lock: commit the written table, then drop the frozen
    /// memtable and the log segments it came from. On any failure the frozen
    /// memtable stays (its data is still in the wal), the job's file is
    /// deleted so retries can't pile up orphans, and writes stop once the new
    /// memtable fills.
    pub(crate) fn finish_flush(
        &mut self,
        job: FlushJob,
        written: io::Result<SSTable>,
    ) -> io::Result<()> {
        let was_poisoned = self.manifest.is_poisoned();
        let mut path = job.path.clone();
        let committed = written.and_then(|mut sstable| {
            // A compaction's edit (reservation, commit or move) may have moved
            // the manifest's `next` past this id while the table was written
            // (#17); the manifest only takes a new table at or past `next`.
            // Give the file a fresh id first. A crash after the rename leaves
            // a table at or past `next` that startup adopts; before it, a
            // stray below `next` that startup deletes. The wal has the data
            // either way.
            let mut id = job.id;
            if id < self.manifest.version().next {
                let fresh = self.next_id;
                self.next_id += 1;
                let to = self.dir.join(sst_name(fresh));
                self.env.rename(&path, &to)?;
                path = to;
                self.env.sync_dir(&self.dir.join(MANIFEST_NAME))?;
                sstable.set_path(path.clone());
                id = fresh;
            }
            // the manifest edit is the commit: a crash before it leaves a
            // table that startup adopts, with the data also still in the wal
            self.manifest.append(&Edit {
                add: vec![(id, 0)],
                del: vec![],
                next: self.next_id,
                log: Some(job.log),
                rsv: None,
            })?;
            Ok((id, sstable))
        });
        let (id, sstable) = match committed {
            Ok(done) => done,
            Err(e) => {
                // If the append got as far as writing (the handle is now
                // poisoned), its record may be on disk and reopen may list
                // this table: keep the file. Otherwise nothing refers to it.
                let mut tmp = job.path.clone().into_os_string();
                tmp.push(TMP_SUFFIX);
                let _ = self.env.remove_file(&PathBuf::from(tmp));
                if was_poisoned || !self.manifest.is_poisoned() {
                    let _ = self.env.remove_file(&path);
                }
                self.flush_error = Some(e.to_string());
                return Err(e);
            }
        };
        self.flush_error = None;
        self.frozen = None;
        self.stats.flushes += 1;
        self.stats.flush_bytes += sstable.file_len();
        self.levels[0].insert(
            0,
            Table {
                id,
                sst: Arc::new(sstable),
            },
        );

        // Committed: segments older than the frozen memtable's are obsolete.
        // Newer ones hold writes made since, even if a put rotated meanwhile.
        // Deleted, never truncated in place; one that fails to delete is
        // cleaned up at open.
        for path in self.env.read_dir(&self.dir)? {
            let old = segment_seq(&path).is_some_and(|seq| seq < job.log)
                || path.file_name().is_some_and(|n| n == LEGACY_WAL);
            if old {
                if let Err(e) = self.env.remove_file(&path) {
                    log_warn!(
                        self.env,
                        "flush: {} left for startup to delete: {e}",
                        path.display()
                    );
                }
            }
        }
        Ok(())
    }

    /// Merges every table into the bottom level, keeping only the newest
    /// version of each key and dropping every tombstone (nothing older is left
    /// below). The memtable is left alone. Leveled compaction (#10) runs on its
    /// own after flushes and rewrites far less; this is the manual "squash
    /// everything" pass.
    #[cfg(test)]
    pub fn compact(&mut self) -> io::Result<()> {
        self.run_compaction_step(true).map(drop)
    }

    /// Runs leveled compaction until no level is over its target (#10).
    #[cfg(test)]
    pub fn compact_levels(&mut self) -> io::Result<()> {
        // each pass moves data strictly down, so this terminates; the bound is
        // a guard against a picker bug spinning forever
        for _ in 0..COMPACTION_JOBS_PER_RUN {
            if !self.run_compaction_step(false)? {
                return Ok(());
            }
        }
        Ok(())
    }

    // Merges exactly `inputs` into level `out` (tests drive the picker's
    // edge cases through this).
    #[cfg(test)]
    fn run_compaction(&mut self, inputs: &[(usize, u64)], out: u8) -> io::Result<()> {
        match self.begin_job(inputs.to_vec(), out, true)? {
            Some(Compaction::Merge(job)) => {
                let written = job.write(&mut |_| Ok(()));
                let old = self.finish_compaction(job, written)?;
                unlink_inputs(&self.env, &self.dir, &old);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    // One compaction start to finish, holding `self` throughout: what the
    // engine does across three lock scopes (#17), for direct callers.
    #[cfg(test)]
    fn run_compaction_step(&mut self, manual: bool) -> io::Result<bool> {
        match self.begin_compaction(manual)? {
            None => Ok(false),
            Some(Compaction::Moved) => Ok(true),
            Some(Compaction::Merge(job)) => {
                let written = job.write(&mut |_| Ok(()));
                let old = self.finish_compaction(job, written)?;
                unlink_inputs(&self.env, &self.dir, &old);
                Ok(true)
            }
        }
    }

    /// There is a compaction to run (a level over target), and automatic
    /// compaction isn't paused.
    pub(crate) fn wants_compaction(&self) -> bool {
        !self.compaction_paused && self.pick().is_some()
    }

    #[cfg(test)]
    pub(crate) fn l0_len(&self) -> usize {
        self.levels[0].len()
    }

    /// L0 is at the stop trigger and compaction could still drain it.
    pub(crate) fn l0_stopped(&self) -> bool {
        !self.compaction_paused && self.levels[0].len() >= self.opts.l0_stop
    }

    /// What a compaction thread needs to rate-limit and unlink.
    pub(crate) fn env_and_dir(&self) -> (EnvRef, PathBuf) {
        (self.env.clone(), self.dir.clone())
    }

    /// The live tables, kept on disk until the snapshot is dropped (#48).
    /// Whatever is only in the memtable is not in it: flush first.
    pub(crate) fn snapshot(&self) -> Snapshot {
        let tables = self
            .levels
            .iter()
            .enumerate()
            .flat_map(|(level, tables)| tables.iter().map(move |t| (level as u8, t)))
            .map(|(level, t)| SnapshotTable {
                id: t.id,
                level,
                path: t.sst.path().to_path_buf(),
                size: t.sst.file_len(),
            })
            .collect();
        Snapshot::pin(
            self.env.clone(),
            self.dir.clone(),
            self.pins.clone(),
            tables,
            self.manifest.version(),
        )
    }

    pub(crate) fn pause_compaction(&mut self) {
        self.compaction_paused = true;
    }

    /// Step 1 of a compaction, under the engine's write lock (#17): picks
    /// the inputs (every table for a manual compaction, else `pick()`),
    /// commits a trivial move on the spot, or reserves the output ids and
    /// returns the job. A failure in an automatic compaction pauses it until
    /// reopen.
    pub(crate) fn begin_compaction(&mut self, manual: bool) -> io::Result<Option<Compaction>> {
        if !manual && self.compaction_paused {
            return Ok(None);
        }
        let begun = self.begin_compaction_inner(manual);
        if begun.is_err() && !manual {
            self.compaction_paused = true;
        }
        begun
    }

    fn begin_compaction_inner(&mut self, manual: bool) -> io::Result<Option<Compaction>> {
        let (inputs, out) = if manual {
            if self.sstable_count() < 2 {
                return Ok(None);
            }
            let inputs: Vec<(usize, u64)> = self
                .levels
                .iter()
                .enumerate()
                .flat_map(|(n, level)| level.iter().map(move |t| (n, t.id)))
                .collect();
            (inputs, MAX_LEVEL)
        } else {
            match self.pick() {
                Some(p) => p,
                None => return Ok(None),
            }
        };
        self.begin_job(inputs, out, manual)
    }

    fn begin_job(
        &mut self,
        inputs: Vec<(usize, u64)>,
        out: u8,
        manual: bool,
    ) -> io::Result<Option<Compaction>> {
        // One L1+ table with nothing to merge with below: relabel it, don't
        // rewrite it. Its tombstones stay; they still shadow deeper levels.
        if let [(from, id)] = *inputs {
            if from > 0 && from < out as usize {
                let t = self.levels[from].iter().find(|t| t.id == id);
                let range = t.and_then(|t| key_range(std::iter::once(&*t.sst)));
                let clear = range.is_some_and(|(lo, hi)| {
                    self.overlapping(out as usize, &lo, &hi).next().is_none()
                });
                if clear {
                    self.move_table(from, id, out)?;
                    return Ok(Some(Compaction::Moved));
                }
            }
        }
        // inputs in version order: level, then position within the level
        // (L0 is newest first, L1+ tables don't overlap so order is moot)
        let mut picked: Vec<Arc<SSTable>> = Vec::new();
        for (n, level) in self.levels.iter().enumerate() {
            picked.extend(
                level
                    .iter()
                    .filter(|t| inputs.contains(&(n, t.id)))
                    .map(|t| Arc::clone(&t.sst)),
            );
        }
        let in_bytes: u64 = picked.iter().map(|t| t.file_len()).sum();
        let range = key_range(picked.iter().map(|t| &**t));

        // Every table at the output level that overlaps the inputs must be an
        // input itself, or the installed level would overlap and the next
        // open would refuse it. Checked before anything is written, so a
        // picker bug is an error, never a stuck database.
        // Same for every level the output skips over: older data left there
        // would sit above the newer output.
        // Holds until the commit too: only a compaction changes L1+, one runs
        // at a time, and a flush only adds newer tables to L0 (#17).
        if let Some((lo, hi)) = &range {
            let first = inputs.iter().map(|&(n, _)| n).min().unwrap_or(0);
            for n in (first + 1)..=(out as usize) {
                if let Some(t) = self
                    .overlapping(n, lo, hi)
                    .find(|t| !inputs.contains(&(n, t.id)))
                {
                    return Err(io::Error::other(format!(
                        "compaction into L{out} would leave {} at L{n} unmerged",
                        sst_name(t.id)
                    )));
                }
            }
        }

        // A tombstone can be dropped only if nothing below the output level
        // could still hold an older value for its key.
        let keep_tombstones = range.as_ref().is_some_and(|(lo, hi)| {
            ((out as usize + 1)..self.levels.len())
                .any(|n| self.overlapping(n, lo, hi).next().is_some())
        });

        // Durability: the output ids are reserved in the manifest (`rsv`)
        // before anything is written. Until the commit edit they are unlisted
        // ids below `next`, which startup deletes as garbage; it never adopts
        // them into L0, where they would shadow newer data. The commit is one
        // edit that adds every output and deletes every input, so a crash
        // leaves exactly one of the two sets live.
        // Outputs are cut once a table reaches table_target, and output bytes
        // never exceed input bytes, so this many ids always suffice.
        let target = self.opts.table_target.max(1);
        let reserve = in_bytes / target + 2;
        let lo_id = self.next_id;
        let hi_id = lo_id + reserve;
        self.manifest.append(&Edit {
            add: vec![],
            del: vec![],
            next: hi_id,
            log: None,
            rsv: Some((lo_id, hi_id)),
        })?;
        self.next_id = hi_id;
        Ok(Some(Compaction::Merge(CompactionJob {
            inputs,
            picked,
            out,
            lo_id,
            hi_id,
            keep_tombstones,
            target,
            manual,
            env: self.env.clone(),
            dir: self.dir.clone(),
            committed: false,
        })))
    }

    /// Step 3, under the write lock: commits the outputs in one edit that
    /// also deletes the inputs, and installs them. Returns the input files
    /// for the caller to unlink after releasing the lock: from the install
    /// on, no new reader can find them, and every older reader held the read
    /// lock for its whole read, so it is done. A crash before the unlink
    /// leaves garbage below `next`, which open deletes.
    /// A failed automatic compaction pauses compaction until reopen; a
    /// cancelled one (Interrupted) doesn't. Either way the job's files are
    /// deleted when it drops.
    pub(crate) fn finish_compaction(
        &mut self,
        mut job: CompactionJob,
        written: io::Result<Vec<Table>>,
    ) -> io::Result<Vec<PathBuf>> {
        let result = self.commit_compaction(&mut job, written);
        if let Err(e) = &result {
            if !job.manual && e.kind() != io::ErrorKind::Interrupted {
                self.compaction_paused = true;
            }
        }
        result
    }

    fn commit_compaction(
        &mut self,
        job: &mut CompactionJob,
        written: io::Result<Vec<Table>>,
    ) -> io::Result<Vec<PathBuf>> {
        let outputs = written?;
        // nothing else removes tables, but a bug here would install outputs
        // over data that is gone or moved: refuse instead
        for &(n, id) in &job.inputs {
            if !self.levels[n].iter().any(|t| t.id == id) {
                return Err(io::Error::other(format!(
                    "compaction input {} left L{n} while it was merged",
                    sst_name(id)
                )));
            }
        }
        let old_ids: Vec<u64> = job.inputs.iter().map(|&(_, id)| id).collect();
        let was_poisoned = self.manifest.is_poisoned();
        let appended = self.manifest.append(&Edit {
            add: outputs.iter().map(|t| (t.id, job.out)).collect(),
            del: old_ids.clone(),
            next: self.next_id,
            log: None,
            rsv: None,
        });
        if let Err(e) = appended {
            // The append got as far as writing (the handle is now poisoned):
            // its record may be on disk, and reopen may list these outputs.
            // Keep them; reopen adopts them if listed and sweeps them if not.
            if !was_poisoned && self.manifest.is_poisoned() {
                job.committed = true;
            }
            return Err(e);
        }
        job.committed = true;
        self.stats.compactions += 1;
        self.stats.compaction_bytes += outputs.iter().map(|t| t.sst.file_len()).sum::<u64>();

        // install: inputs out of every level, outputs into `out` in key order
        let mut old: Vec<PathBuf> = Vec::new();
        for level in self.levels.iter_mut() {
            let (gone, keep): (Vec<Table>, Vec<Table>) = std::mem::take(level)
                .into_iter()
                .partition(|t| old_ids.contains(&t.id));
            *level = keep;
            old.extend(gone.iter().map(|t| t.sst.path().to_path_buf()));
        }
        let level = &mut self.levels[job.out as usize];
        level.extend(outputs);
        level.sort_by(|a, b| a.sst.smallest().cmp(&b.sst.smallest()));
        debug_assert!(check_level(level, job.out as usize, &self.dir).is_ok());
        // a backup still copying one of these deletes it afterwards
        Ok(self.pins.retire(old))
    }

    // The next compaction, as (inputs as (level, id), output level), or None.
    fn pick(&self) -> Option<(Vec<(usize, u64)>, u8)> {
        // L0 first: all of it, so no older overlapping L0 table is left above
        // newer data that moved down, plus the L1 tables it overlaps
        let l0: Vec<&Table> = self.levels[0]
            .iter()
            .filter(|t| t.sst.smallest().is_some())
            .collect();
        if !self.levels[0].is_empty() && self.levels[0].len() >= self.opts.l0_trigger {
            let mut inputs: Vec<(usize, u64)> = self.levels[0].iter().map(|t| (0, t.id)).collect();
            if let Some((lo, hi)) = key_range(l0.iter().map(|t| &*t.sst)) {
                inputs.extend(self.overlapping(1, &lo, &hi).map(|t| (1, t.id)));
            }
            return Some((inputs, 1));
        }
        // then the shallowest level over its target: its largest table plus
        // the tables it overlaps one level down
        for n in 1..MAX_LEVEL {
            let target = self.opts.level_target(n)?;
            let level = &self.levels[n as usize];
            if level.iter().map(|t| t.sst.file_len()).sum::<u64>() <= target {
                continue;
            }
            // the table that drags the fewest bytes below along with it, per
            // byte of its own (RocksDB's kMinOverlappingRatio)
            let below = |t: &Table| -> u64 {
                match (t.sst.smallest(), t.sst.largest()) {
                    (Some(lo), Some(hi)) => self
                        .overlapping(n as usize + 1, lo, hi)
                        .map(|o| o.sst.file_len())
                        .sum(),
                    _ => 0,
                }
            };
            let victim = level.iter().min_by(|a, b| {
                let ra = below(a) as f64 / a.sst.file_len().max(1) as f64;
                let rb = below(b) as f64 / b.sst.file_len().max(1) as f64;
                ra.total_cmp(&rb)
            })?;
            let (lo, hi) = key_range(std::iter::once(&*victim.sst))?;
            let mut inputs = vec![(n as usize, victim.id)];
            inputs.extend(
                self.overlapping(n as usize + 1, &lo, &hi)
                    .map(|t| (n as usize + 1, t.id)),
            );
            return Some((inputs, n + 1));
        }
        None
    }

    fn overlapping<'a>(
        &'a self,
        level: usize,
        lo: &'a str,
        hi: &'a str,
    ) -> impl Iterator<Item = &'a Table> {
        self.levels[level]
            .iter()
            .filter(move |t| overlaps(&t.sst, lo, hi))
    }

    fn move_table(&mut self, from: usize, id: u64, out: u8) -> io::Result<()> {
        self.manifest.append(&Edit {
            add: vec![(id, out)],
            del: vec![id],
            next: self.next_id,
            log: None,
            rsv: None,
        })?;
        let pos = self.levels[from]
            .iter()
            .position(|t| t.id == id)
            .expect("picked table is live");
        let table = self.levels[from].remove(pos);
        let level = &mut self.levels[out as usize];
        level.push(table);
        level.sort_by(|a, b| a.sst.smallest().cmp(&b.sst.smallest()));
        debug_assert!(check_level(level, out as usize, &self.dir).is_ok());
        self.stats.compactions += 1;
        Ok(())
    }

    /// Table count per level, L0 first.
    #[cfg(test)]
    pub fn level_counts(&self) -> Vec<usize> {
        self.levels.iter().map(Vec::len).collect()
    }

    pub fn sstable_count(&self) -> usize {
        self.levels.iter().map(Vec::len).sum()
    }

    pub fn stats(&self) -> Stats {
        Stats {
            wal_bytes: self.retired_wal_bytes + self.wal.bytes_written(),
            sstable_bytes: self.tables().map(|t| t.sst.file_len()).sum(),
            index_memory_bytes: self.tables().map(|t| t.sst.index_memory() as u64).sum(),
            ..self.stats
        }
    }

    /// Leveled compaction after a flush. The flushed data is already durable,
    /// so a failure is logged and pauses automatic compaction until reopen.
    #[cfg(test)]
    pub fn auto_compact(&mut self) {
        if self.compaction_paused {
            return;
        }
        if let Err(e) = self.compact_levels() {
            crate::log::log_error!(
                self.env,
                "compaction failed, paused until the database is reopened: {e}"
            );
            self.compaction_paused = true;
        }
    }

    #[cfg(test)]
    fn flush_if_full(&mut self) -> io::Result<()> {
        if self.memtable.is_full() {
            self.flush()?;
            // the write that triggered this is already durable in the wal, so
            // a failed compaction is logged rather than failing the put; the
            // inputs stay live and the next flush tries again
            self.auto_compact();
        }
        Ok(())
    }
}

#[cfg(test)]
mod kills;

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    // no tempfile crate, so directories are named by pid plus a counter
    fn temp_dir() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "youdahedb-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn open(dir: &Path) -> LsmTree {
        LsmTree::open(dir.to_str().unwrap()).expect("open failed")
    }

    fn small_opts() -> Options {
        Options {
            l0_trigger: 2,
            level_base: 6 * 1024,
            level_multiplier: 4,
            table_target: 2 * 1024,
            l0_stop: 6,
            ..Options::default()
        }
    }

    fn open_small(dir: &Path) -> LsmTree {
        LsmTree::open_with(dir.to_str().unwrap(), small_opts()).expect("open failed")
    }

    // every L1+ level sorted, non-overlapping, no empty tables
    fn assert_levels_ok(db: &LsmTree) {
        for (n, level) in db.levels.iter().enumerate().skip(1) {
            assert!(
                level.iter().all(|t| t.sst.smallest().is_some()),
                "empty table at L{n}"
            );
            check_level(level, n, &db.dir).unwrap();
        }
    }

    #[test]
    fn l0_trigger_moves_everything_to_l1_without_overlap() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        for round in 0..2 {
            for k in 0..200 {
                db.put(&format!("k{k:04}"), &format!("v{round}-{k}"))
                    .unwrap();
            }
            db.flush().unwrap();
        }
        db.compact_levels().unwrap();
        assert_eq!(db.levels[0].len(), 0);
        assert!(
            db.levels[1].len() > 1,
            "output should be split: {:?}",
            db.level_counts()
        );
        assert_levels_ok(&db);
        for k in 0..200 {
            assert_eq!(
                db.get(&format!("k{k:04}")).unwrap(),
                Some(format!("v1-{k}"))
            );
        }
        drop(db);
        let db = open_small(&dir);
        assert_eq!(db.level_counts()[0], 0);
        assert_eq!(db.get("k0007").unwrap(), Some("v1-7".into()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn newer_l0_value_beats_a_compaction_output_with_a_higher_id() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        db.put("a", "ancient").unwrap();
        db.flush().unwrap();
        let l0: Vec<(usize, u64)> = db.levels[0].iter().map(|t| (0, t.id)).collect();
        db.run_compaction(&l0, 2).unwrap(); // L2: a=ancient
        db.put("a", "old").unwrap();
        db.flush().unwrap();
        db.put("b", "x").unwrap();
        db.flush().unwrap();
        db.compact_levels().unwrap(); // L1: a=old
        db.put("a", "new").unwrap();
        db.flush().unwrap(); // L0: a=new

        // L1 -> L2 overlaps, so it is a real merge whose output gets an id
        // above the L0 table
        let l1: Vec<(usize, u64)> = db.levels[1].iter().map(|t| (1, t.id)).collect();
        // leaving out the overlapping L2 table is refused before any write
        assert!(db.run_compaction(&l1, 2).is_err());
        let mut inputs = l1;
        inputs.extend(db.levels[2].iter().map(|t| (2, t.id)));
        db.run_compaction(&inputs, 2).unwrap();
        assert!(db.levels[2][0].id > db.levels[0][0].id);
        assert_eq!(db.get("a").unwrap(), Some("new".into()));
        drop(db);
        let db = open_small(&dir);
        assert_eq!(db.get("a").unwrap(), Some("new".into()));
        let scanned: Vec<_> = db
            .scan_merge()
            .unwrap()
            .live()
            .map(|e| e.unwrap())
            .collect();
        assert_eq!(
            scanned,
            vec![("a".into(), "new".into()), ("b".into(), "x".into())]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tombstone_is_kept_while_a_deeper_level_holds_the_key() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        db.put("a", "1").unwrap();
        db.put("z", "1").unwrap();
        db.flush().unwrap();
        let ids: Vec<(usize, u64)> = db.levels[0].iter().map(|t| (0, t.id)).collect();
        db.run_compaction(&ids, 3).unwrap(); // a lives at L3
        db.delete("a").unwrap();
        db.flush().unwrap();
        db.put("b", "1").unwrap();
        db.flush().unwrap();
        db.compact_levels().unwrap(); // L0 -> L1: L3 overlaps, tombstone must stay
        assert_eq!(db.get("a").unwrap(), None);
        let l1_has_tombstone = db.levels[1].iter().any(|t| {
            t.sst
                .iter_entries()
                .unwrap()
                .any(|e| e.unwrap() == ("a".into(), None))
        });
        assert!(l1_has_tombstone);
        // a full compact to the bottom drops it
        db.compact().unwrap();
        let all: Vec<_> = db.levels[3][0]
            .sst
            .iter_entries()
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        assert!(all.iter().all(|(_, v)| v.is_some()));
        assert_eq!(db.get("a").unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn crash_between_reserve_and_commit_leaves_outputs_as_garbage() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        db.put("a", "old").unwrap();
        db.flush().unwrap();
        db.put("b", "x").unwrap();
        db.flush().unwrap();
        db.compact_levels().unwrap();
        db.put("a", "new").unwrap();
        db.flush().unwrap();
        // simulate: reserve ids, write an output holding a stale value, crash
        let lo = db.next_id;
        db.manifest
            .append(&Edit {
                next: lo + 2,
                rsv: Some((lo, lo + 2)),
                ..Edit::default()
            })
            .unwrap();
        let mut stale = MemTable::new();
        stale.put("a".into(), "old".into());
        SSTable::flush_from_memtable(&crate::env::std_env(), &stale, &dir.join(sst_name(lo)))
            .unwrap();
        drop(db);

        let db = open_small(&dir);
        assert!(
            !dir.join(sst_name(lo)).exists(),
            "orphan output must be deleted"
        );
        assert!(db.tables().all(|t| t.id != lo));
        assert_eq!(db.get("a").unwrap(), Some("new".into()));
        qa_assert_no_stray(&dir, &db, "after crash");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_compaction_leaves_no_files_and_pauses_until_reopen() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        for round in 0..2 {
            for k in 0..300 {
                db.put(&format!("k{k:04}"), &format!("v{round}-{}", "x".repeat(40)))
                    .unwrap();
            }
            db.flush().unwrap();
        }
        // flip a byte in the last record of the older table: the merge writes
        // a few outputs, then hits the checksum error
        let victim = db.levels[0][1].sst.path().to_path_buf();
        // 3/5 of the way in is inside the record region: the index, filter
        // and footer take far less than the last 2/5 of the file
        let mut bytes = fs::read(&victim).unwrap();
        let at = bytes.len() * 3 / 5;
        bytes[at] ^= 0xFF;
        fs::write(&victim, &bytes).unwrap();

        let live_before = qa_sst_files(&dir);
        db.auto_compact();
        assert!(db.compaction_paused);
        assert_eq!(
            qa_sst_files(&dir),
            live_before,
            "partial outputs must be deleted"
        );
        assert!(fs::read_dir(&dir).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(TMP_SUFFIX)
        }));
        // paused: another flush does not retry (and write) again
        db.put("z", "1").unwrap();
        db.flush().unwrap();
        let next_before = db.next_id;
        db.auto_compact();
        assert_eq!(db.next_id, next_before);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overlapping_tables_in_one_level_refuse_to_open() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        db.put("a", "1").unwrap();
        db.put("m", "1").unwrap();
        db.flush().unwrap();
        db.put("c", "2").unwrap();
        db.put("z", "2").unwrap();
        db.flush().unwrap();
        let ids: Vec<u64> = db.levels[0].iter().map(|t| t.id).collect();
        let next = db.next_id;
        drop(db);
        // hand-edit: both tables "moved" to L1 although their ranges overlap
        let mut m = Manifest::open(&crate::env::std_env(), &dir)
            .unwrap()
            .unwrap();
        m.append(&Edit {
            next: next + 2,
            rsv: Some((next, next + 2)),
            ..Edit::default()
        })
        .unwrap();
        for (i, id) in ids.iter().enumerate() {
            fs::copy(dir.join(sst_name(*id)), dir.join(sst_name(next + i as u64))).unwrap();
        }
        m.append(&Edit {
            add: vec![(next, 1), (next + 1, 1)],
            del: ids.clone(),
            next: next + 2,
            ..Edit::default()
        })
        .unwrap();
        drop(m);
        let before = qa_sst_files(&dir);
        let err = LsmTree::open_with(dir.to_str().unwrap(), small_opts())
            .err()
            .expect("must refuse");
        assert!(err.to_string().contains("overlap"), "{err}");
        assert_eq!(
            qa_sst_files(&dir),
            before,
            "a refused open must not touch the directory"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn leveled_matches_a_model_through_random_writes_and_reopens() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        let mut model = std::collections::BTreeMap::new();
        let mut rng: u64 = 0x9e3779b97f4a7c15;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for step in 0..4000 {
            let k = format!("key{:03}", next() % 300);
            match next() % 10 {
                0..=5 => {
                    let v = format!("v{step}-{}", "x".repeat((next() % 60) as usize));
                    db.put(&k, &v).unwrap();
                    model.insert(k, v);
                }
                6 | 7 => {
                    db.delete(&k).unwrap();
                    model.remove(&k);
                }
                8 => {
                    db.flush().unwrap();
                    db.compact_levels().unwrap();
                    assert_levels_ok(&db);
                }
                _ if step % 97 == 0 => {
                    drop(db);
                    db = open_small(&dir);
                    assert_levels_ok(&db);
                }
                _ => {}
            }
        }
        for (k, v) in &model {
            assert_eq!(db.get(k).unwrap().as_ref(), Some(v), "{k}");
        }
        for i in 0..300 {
            let k = format!("key{i:03}");
            assert_eq!(db.get(&k).unwrap(), model.get(&k).cloned(), "{k}");
        }
        let scanned: Vec<_> = db
            .scan_merge()
            .unwrap()
            .live()
            .map(|e| e.unwrap())
            .collect();
        let expected: Vec<_> = model.into_iter().collect();
        assert_eq!(scanned, expected);
        assert!(
            db.level_counts()[1..].iter().any(|&n| n > 0),
            "{:?}",
            db.level_counts()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    // Compaction write amplification, leveled vs the old full merge, on the
    // same workload: random overwrites, flushed every `per_flush` entries.
    // Bypasses the wal (it is the same for both) so it runs in seconds.
    // Ratio = (flushed + compacted bytes) / flushed bytes.
    fn compaction_write_amp(leveled: bool, puts: u64, keys: u64, per_flush: u64) -> f64 {
        let dir = temp_dir();
        let opts = if leveled {
            Options {
                l0_trigger: 4,
                level_base: 1 << 20,
                level_multiplier: 10,
                table_target: 256 << 10,
                l0_stop: 12,
                ..Options::default()
            }
        } else {
            Options {
                l0_trigger: usize::MAX,
                level_base: u64::MAX,
                level_multiplier: 10,
                table_target: u64::MAX,
                l0_stop: usize::MAX,
                ..Options::default()
            }
        };
        let mut db = LsmTree::open_with(dir.to_str().unwrap(), opts).unwrap();
        let mut rng: u64 = 42;
        for i in 0..puts {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            db.memtable.put(
                format!("key{:08}", (rng >> 33) % keys),
                format!("{i:0>100}"),
            );
            if (i + 1) % per_flush == 0 {
                db.flush().unwrap();
                if leveled {
                    db.compact_levels().unwrap();
                } else if db.stats.flushes.is_multiple_of(4) {
                    db.compact().unwrap();
                }
            }
        }
        let s = db.stats();
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
        (s.flush_bytes + s.compaction_bytes) as f64 / s.flush_bytes as f64
    }

    #[test]
    fn leveled_writes_less_than_the_full_merge() {
        // a growing dataset: the full merge's cost grows with it, leveled's
        // stays bounded by the level fan-out
        let full = compaction_write_amp(false, 60_000, 1 << 40, 400);
        let leveled = compaction_write_amp(true, 60_000, 1 << 40, 400);
        eprintln!("compaction write amp: full {full:.2}x, leveled {leveled:.2}x");
        assert!(leveled < full, "leveled {leveled:.2}x vs full {full:.2}x");
    }

    /// Bigger run for the README numbers: cargo test --release --lib
    /// measure_write_amp -- --ignored --nocapture
    #[test]
    #[ignore]
    fn measure_write_amp() {
        for (puts, keys) in [
            (1_000_000, 100_000),
            (1_000_000, 1 << 40),
            (3_000_000, 1 << 40),
        ] {
            let full = compaction_write_amp(false, puts, keys, 20_000);
            let leveled = compaction_write_amp(true, puts, keys, 20_000);
            println!("{puts} puts over {keys} keys: full merge {full:.2}x, leveled {leveled:.2}x");
        }
    }

    #[test]
    fn reads_see_active_then_frozen_then_tables_during_a_flush() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.put("b", "1").unwrap();
        db.flush().unwrap(); // L0: a=1 b=1
        db.put("a", "2").unwrap();
        db.delete("b").unwrap();
        db.put("c", "2").unwrap();
        let job = db
            .begin_flush(true)
            .unwrap()
            .expect("memtable is non-empty");
        assert!(db.memtable.is_empty() && db.frozen.is_some());
        // writes keep landing in the fresh memtable mid-flush
        db.put("a", "3").unwrap_or_else(|e| panic!("{e}"));
        db.delete("c").unwrap();
        db.put("b", "3").unwrap();
        let check = |db: &LsmTree| {
            assert_eq!(db.get("a").unwrap(), Some("3".into()));
            assert_eq!(db.get("b").unwrap(), Some("3".into()));
            assert_eq!(db.get("c").unwrap(), None);
            let scanned: Vec<_> = db
                .scan_merge()
                .unwrap()
                .live()
                .map(|e| e.unwrap())
                .collect();
            assert_eq!(
                scanned,
                vec![("a".into(), "3".into()), ("b".into(), "3".into())]
            );
        };
        check(&db);
        // frozen shadows L0: the delete of b in the frozen table hides b=1
        assert!(matches!(
            db.frozen.as_ref().unwrap().mem.get("b"),
            Lookup::Deleted
        ));
        let written = job.write();
        check(&db);
        db.finish_flush(job, written).unwrap();
        assert!(db.frozen.is_none());
        check(&db);
        drop(db);
        let db = open(&dir);
        check(&db);
        fs::remove_dir_all(&dir).unwrap();
    }

    // #17: a compaction that commits while a flush is writing moves the
    // manifest's `next` past the flush's id. The flush must still commit
    // (under a fresh id), not fail and stop every write.
    #[test]
    fn a_flush_commits_after_a_compaction_moved_next_past_its_id() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for round in 0..3 {
            db.put("a", &format!("old{round}")).unwrap();
            db.put(&format!("k{round}"), "v").unwrap();
            db.flush().unwrap();
        }
        db.put("a", "frozen").unwrap();
        let job = db.begin_flush(true).unwrap().unwrap();
        let stale = job.id;
        db.put("b", "active").unwrap();
        let written = job.write();
        db.compact().unwrap(); // reserves and commits ids past `stale`
        assert!(db.manifest.version().next > stale);
        db.finish_flush(job, written).unwrap();
        assert!(db.frozen.is_none() && db.flush_error.is_none());
        let id = db.levels[0][0].id;
        assert!(id > stale, "kept the stale id {stale}");
        assert_eq!(db.get("a").unwrap(), Some("frozen".into()));
        qa_assert_no_stray(&dir, &db, "after re-id");
        drop(db);
        let db = open(&dir);
        assert_eq!(db.get("a").unwrap(), Some("frozen".into()));
        assert_eq!(db.get("b").unwrap(), Some("active".into()));
        assert_eq!(db.get("k1").unwrap(), Some("v".into()));
        assert!(db.levels[0].iter().any(|t| t.id == id));
        qa_assert_no_stray(&dir, &db, "after reopen");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn begin_flush_without_force_only_takes_a_full_memtable() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        assert!(db.begin_flush(false).unwrap().is_none());
        assert!(db.frozen.is_none());
        db.memtable = MemTable::with_capacity(1);
        db.memtable.put("a".into(), "1".into());
        assert!(db.begin_flush(false).unwrap().is_some());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn crash_between_freeze_and_commit_loses_nothing() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "frozen").unwrap();
        let job = db.begin_flush(true).unwrap().unwrap();
        db.put("b", "active").unwrap();
        job.write().unwrap(); // the file lands, the commit never does
        drop(db);
        let db = open(&dir);
        assert_eq!(db.get("a").unwrap(), Some("frozen".into()));
        assert_eq!(db.get("b").unwrap(), Some("active".into()));
        qa_assert_no_stray(&dir, &db, "after crash");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_flush_keeps_the_data_stops_writes_when_full_and_recovers() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.memtable = MemTable::with_capacity(64);
        db.put_no_flush("a", "1").unwrap();
        let job = db.begin_flush(true).unwrap().unwrap();
        let path = job.path.clone();
        let written = job.write();
        assert!(path.exists());
        let err = db.finish_flush(job, written.and(Err(io::Error::other("disk full"))));
        assert!(err.is_err());
        assert!(!path.exists(), "the failed job's table must be deleted");
        assert!(db.frozen.is_some());
        assert_eq!(db.get("a").unwrap(), Some("1".into()));
        // not retried on every write
        assert!(db.begin_flush(false).unwrap().is_none());
        // writes continue until the new memtable fills, then stop
        db.put_no_flush("b", &"x".repeat(80)).unwrap();
        assert!(db.memtable_full());
        let refused = db.put_no_flush("c", "1").unwrap_err();
        assert!(refused.to_string().contains("writes stopped"), "{refused}");
        // an explicit flush retries: frozen first, then the active memtable
        db.flush().unwrap();
        assert!(db.frozen.is_none() && db.memtable.is_empty() && db.flush_error.is_none());
        db.put_no_flush("c", "1").unwrap();
        for (k, v) in [("a", "1"), ("c", "1")] {
            assert_eq!(db.get(k).unwrap(), Some(v.into()));
        }
        drop(db);
        let db = open(&dir);
        assert_eq!(db.get("b").unwrap(), Some("x".repeat(80)));
        qa_assert_no_stray(&dir, &db, "after retry");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn commit_deletes_only_segments_older_than_the_frozen_memtable() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        let job = db.begin_flush(true).unwrap().unwrap();
        let log = job.log;
        db.put("b", "1").unwrap();
        db.rotate_wal().unwrap(); // as a put during the write would
        db.put("c", "1").unwrap();
        let written = job.write();
        db.finish_flush(job, written).unwrap();
        let mut segs: Vec<u64> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| segment_seq(&e.unwrap().path()))
            .collect();
        segs.sort();
        assert_eq!(segs, vec![log, log + 1]);
        drop(db);
        let db = open(&dir);
        for k in ["a", "b", "c"] {
            assert_eq!(db.get(k).unwrap(), Some("1".into()), "{k}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_then_read() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();

        assert_eq!(db.get("k").unwrap(), Some("v".to_string()));
        assert_eq!(db.get("missing").unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_finds_a_key_after_it_was_flushed() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();
        db.flush().unwrap();

        assert!(db.memtable.is_empty(), "flush must empty the memtable");
        assert_eq!(db.sstable_count(), 1);
        // the whole point of #3: this read has to reach disk
        assert_eq!(db.get("k").unwrap(), Some("v".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn newest_version_wins_across_layers() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "oldest").unwrap();
        db.flush().unwrap();
        db.put("k", "middle").unwrap();
        db.flush().unwrap();
        db.put("k", "newest").unwrap();

        assert_eq!(db.sstable_count(), 2);
        assert_eq!(db.get("k").unwrap(), Some("newest".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // the easiest bug in the read path: continuing past a tombstone into an
    // older sstable that still holds the value
    #[test]
    fn delete_in_memtable_hides_a_flushed_value() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();
        db.flush().unwrap();
        db.delete("k").unwrap();

        assert_eq!(db.get("k").unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flushed_tombstone_still_hides_an_older_value() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();
        db.flush().unwrap();
        db.delete("k").unwrap();
        db.flush().unwrap();

        assert_eq!(db.get("k").unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn put_after_delete_and_flush_revives_the_key() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v1").unwrap();
        db.delete("k").unwrap();
        db.flush().unwrap();
        db.put("k", "v2").unwrap();

        assert_eq!(db.get("k").unwrap(), Some("v2".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // dropping without a clean shutdown, then reopening - the wal is the only
    // thing standing between an unflushed write and losing it
    #[test]
    fn unflushed_writes_survive_a_reopen() {
        let dir = temp_dir();
        {
            let mut db = open(&dir);
            db.put("a", "1").unwrap();
            db.put("b", "2").unwrap();
            db.delete("a").unwrap();
        }

        let db = open(&dir);

        assert_eq!(db.get("a").unwrap(), None);
        assert_eq!(db.get("b").unwrap(), Some("2".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flushed_data_survives_a_reopen() {
        let dir = temp_dir();
        {
            let mut db = open(&dir);
            db.put("a", "1").unwrap();
            db.flush().unwrap();
            db.put("b", "2").unwrap();
        }

        let db = open(&dir);

        assert_eq!(db.sstable_count(), 1);
        assert_eq!(db.get("a").unwrap(), Some("1".to_string()));
        assert_eq!(db.get("b").unwrap(), Some("2".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // if reopening loaded them oldest-first, this returns the stale value
    #[test]
    fn reopen_loads_sstables_newest_first() {
        let dir = temp_dir();
        {
            let mut db = open(&dir);
            db.put("k", "old").unwrap();
            db.flush().unwrap();
            db.put("k", "new").unwrap();
            db.flush().unwrap();
        }

        let db = open(&dir);

        assert_eq!(db.sstable_count(), 2);
        assert_eq!(db.get("k").unwrap(), Some("new".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // a fresh counter would overwrite sst-000000 and lose the first table
    #[test]
    fn flush_after_reopen_does_not_overwrite_an_existing_table() {
        let dir = temp_dir();
        {
            let mut db = open(&dir);
            db.put("a", "1").unwrap();
            db.flush().unwrap();
        }

        let mut db = open(&dir);
        db.put("b", "2").unwrap();
        db.flush().unwrap();

        assert_eq!(db.sstable_count(), 2);
        assert_eq!(db.get("a").unwrap(), Some("1".to_string()));
        assert_eq!(db.get("b").unwrap(), Some("2".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // a crash mid-flush leaves a half-written table behind. It must not stop
    // the directory from opening, and the write it held must come back from
    // the wal instead
    #[test]
    fn a_half_written_table_from_a_crashed_flush_is_ignored_on_open() {
        let dir = temp_dir();
        {
            let mut db = open(&dir);
            db.put("a", "1").unwrap();
            db.flush().unwrap();
            db.put("b", "2").unwrap();
        }

        // what a kill between File::create and the footer write leaves behind
        let partial = dir.join(format!("{}{TMP_SUFFIX}", sst_name(1)));
        fs::write(&partial, [7u8; 5]).unwrap();

        let mut db = open(&dir);

        assert!(!partial.exists(), "leftover .tmp should be deleted");
        assert_eq!(db.sstable_count(), 1);
        assert_eq!(db.get("a").unwrap(), Some("1".to_string()));
        assert_eq!(db.get("b").unwrap(), Some("2".to_string()));

        db.flush().unwrap();
        assert_eq!(db.sstable_count(), 2);
        assert_eq!(db.get("b").unwrap(), Some("2".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flush_leaves_no_tmp_file_behind() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();
        db.flush().unwrap();

        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.contains(&sst_name(0)));
        assert!(!names.iter().any(|n| n.ends_with(TMP_SUFFIX)), "{names:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flushing_an_empty_memtable_writes_nothing() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.flush().unwrap();

        assert_eq!(db.sstable_count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_merges_layers_in_order_and_hides_tombstones() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("b", "old").unwrap();
        db.put("d", "4").unwrap();
        db.flush().unwrap();
        db.put("a", "1").unwrap();
        db.put("b", "new").unwrap();
        db.delete("d").unwrap();

        let out: Vec<_> = db
            .scan_merge()
            .unwrap()
            .live()
            .map(|e| e.unwrap())
            .collect();

        assert_eq!(
            out,
            vec![
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "new".to_string()),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn memtable_filling_up_flushes_on_its_own() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.memtable = MemTable::with_capacity(16);

        for i in 0..10 {
            db.put(&format!("key{i}"), "value").unwrap();
        }

        assert!(
            db.sstable_count() > 0,
            "writes should have triggered a flush"
        );
        assert_eq!(db.get("key0").unwrap(), Some("value".to_string()));
        assert_eq!(db.get("key9").unwrap(), Some("value".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // every live key and value, read through the same path users see
    fn snapshot(db: &LsmTree) -> Vec<(String, String)> {
        db.scan_merge()
            .unwrap()
            .live()
            .map(|e| e.unwrap())
            .collect()
    }

    fn sst_files(dir: &Path) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| sst_id(p).is_some())
            .collect();
        files.sort();
        files
    }

    #[test]
    fn compaction_keeps_only_the_newest_version() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "old").unwrap();
        db.flush().unwrap();
        db.put("k", "new").unwrap();
        db.flush().unwrap();

        db.compact().unwrap();

        assert_eq!(db.sstable_count(), 1);
        assert_eq!(db.get("k").unwrap(), Some("new".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // the tombstone is dropped, so if the older value made it into the merged
    // table there would be nothing left to hide it
    #[test]
    fn compaction_does_not_resurrect_a_deleted_key() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("gone", "v").unwrap();
        db.put("kept", "v").unwrap();
        db.flush().unwrap();
        db.delete("gone").unwrap();
        db.flush().unwrap();

        db.compact().unwrap();
        assert_eq!(db.get("gone").unwrap(), None);
        drop(db);

        let db = open(&dir);
        assert_eq!(db.get("gone").unwrap(), None);
        assert_eq!(db.get("kept").unwrap(), Some("v".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compaction_drops_superseded_versions_and_tombstones_from_disk() {
        let dir = temp_dir();
        let mut db = open(&dir);

        for round in 0..3 {
            db.put("a", &format!("a{round}")).unwrap();
            db.put("b", &format!("b{round}")).unwrap();
            db.flush().unwrap();
        }
        db.delete("b").unwrap();
        db.flush().unwrap();

        db.compact().unwrap();

        let entries: Vec<_> = db.levels[3][0]
            .sst
            .iter_entries()
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        assert_eq!(entries, vec![("a".to_string(), Some("a2".to_string()))]);
        fs::remove_dir_all(&dir).unwrap();
    }

    // the invariant that matters: compaction is invisible to readers
    #[test]
    fn reads_are_identical_before_and_after_compaction() {
        let dir = temp_dir();
        let mut db = open(&dir);

        for round in 0..5 {
            for i in 0..20 {
                let key = format!("key{i:02}");
                match (i + round) % 4 {
                    0 => db.delete(&key).unwrap(),
                    _ => db.put(&key, &format!("r{round}")).unwrap(),
                }
            }
            db.flush().unwrap();
        }
        // unflushed writes sit above the compacted table and must still win
        db.put("key00", "memtable").unwrap();
        db.delete("key01").unwrap();

        let before = snapshot(&db);
        let gets_before: Vec<_> = (0..20)
            .map(|i| db.get(&format!("key{i:02}")).unwrap())
            .collect();

        db.compact().unwrap();
        assert_eq!(db.sstable_count(), 1);
        assert_eq!(snapshot(&db), before);
        let gets_after: Vec<_> = (0..20)
            .map(|i| db.get(&format!("key{i:02}")).unwrap())
            .collect();
        assert_eq!(gets_after, gets_before);
        drop(db);

        let db = open(&dir);
        assert_eq!(snapshot(&db), before);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compacting_only_deleted_keys_leaves_no_tables() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();
        db.flush().unwrap();
        db.delete("k").unwrap();
        db.flush().unwrap();

        db.compact().unwrap();

        assert_eq!(db.sstable_count(), 0);
        assert!(sst_files(&dir).is_empty());
        assert_eq!(db.get("k").unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compaction_after_reopen_does_not_overwrite_an_existing_table() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("a", "1").unwrap();
        db.flush().unwrap();
        db.put("b", "2").unwrap();
        db.flush().unwrap();
        db.compact().unwrap();
        db.put("c", "3").unwrap();
        db.flush().unwrap();
        drop(db);

        let mut db = open(&dir);
        db.compact().unwrap();
        assert_eq!(snapshot(&db).len(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    // Simulates a crash at every point in the cleanup: the merged table is
    // installed, and some newest-first suffix of the old tables is still on
    // disk because deletion runs oldest-first. Every one of those states has to
    // read the same as the finished compaction.
    #[test]
    fn a_crash_partway_through_cleanup_does_not_resurrect_anything() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("dead", "v").unwrap();
        db.put("live", "old").unwrap();
        db.flush().unwrap();
        db.put("live", "new").unwrap();
        db.flush().unwrap();
        db.delete("dead").unwrap();
        db.flush().unwrap();

        let old_files = sst_files(&dir); // oldest first
        let saved: Vec<Vec<u8>> = old_files.iter().map(|p| fs::read(p).unwrap()).collect();
        let expected = snapshot(&db);

        db.compact().unwrap();
        drop(db);

        for survivors in 0..=old_files.len() {
            let first_survivor = old_files.len() - survivors;
            for (path, bytes) in old_files.iter().zip(&saved).skip(first_survivor) {
                fs::write(path, bytes).unwrap();
            }

            let db = open(&dir);
            assert_eq!(
                snapshot(&db),
                expected,
                "{survivors} old table(s) left behind"
            );
            assert_eq!(db.get("dead").unwrap(), None);
            drop(db);

            for path in &old_files {
                let _ = fs::remove_file(path);
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compacting_one_table_or_none_is_a_no_op() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.compact().unwrap();
        assert_eq!(db.sstable_count(), 0);

        db.put("k", "v").unwrap();
        db.flush().unwrap();
        let files = sst_files(&dir);
        db.compact().unwrap();
        assert_eq!(sst_files(&dir), files);
        fs::remove_dir_all(&dir).unwrap();
    }

    // stats count what callers stored against what reached disk, and the
    // byte counts match the files actually on disk
    #[test]
    fn stats_track_logical_and_disk_bytes() {
        let dir = temp_dir();
        let mut db = open(&dir);
        let opened = db.stats();
        assert_eq!(opened.logical_bytes, 0);
        assert_eq!(opened.wal_bytes, crate::record::HEADER_LEN);

        db.put("a", "12345").unwrap();
        db.delete("bb").unwrap();
        let s = db.stats();
        assert_eq!(s.logical_bytes, 1 + 5 + 2);
        assert_eq!(
            s.wal_bytes,
            fs::metadata(dir.join(segment_name(0))).unwrap().len()
        );
        assert!(s.write_amplification() > 1.0);

        db.flush().unwrap();
        db.put("c", "3").unwrap();
        db.flush().unwrap();
        let s = db.stats();
        assert_eq!(s.flushes, 2);
        assert_eq!(s.flush_bytes, s.sstable_bytes);

        db.compact().unwrap();
        let s = db.stats();
        assert_eq!(s.compactions, 1);
        let on_disk: u64 = db
            .tables()
            .map(|t| fs::metadata(t.sst.path()).unwrap().len())
            .sum();
        assert_eq!(s.sstable_bytes, on_disk);
        assert_eq!(s.compaction_bytes, on_disk);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn copy_table(dir: &Path, from: u64, to: u64) {
        fs::copy(dir.join(sst_name(from)), dir.join(sst_name(to))).unwrap();
    }

    // crash after a flush wrote its table but before the manifest edit: the
    // table is an orphan, and its data is still in the wal
    #[test]
    fn uncommitted_flush_is_adopted_and_wal_data_survives() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.flush().unwrap();
        db.put("b", "2").unwrap();
        drop(db);
        copy_table(&dir, 0, 1); // table 1 never got its manifest edit

        let mut db = open(&dir);
        assert_eq!(db.sstable_count(), 2, "adopted: it may hold committed data");
        assert_eq!(db.get("a").unwrap(), Some("1".into()));
        assert_eq!(db.get("b").unwrap(), Some("2".into()));
        db.flush().unwrap(); // and the next id doesn't collide
        drop(db);
        assert_eq!(open(&dir).sstable_count(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    // crash after the compaction commit but before the inputs were unlinked:
    // the inputs are orphans, and the tombstone the merge dropped must not
    // let the old value come back
    #[test]
    fn committed_compaction_leftovers_are_deleted_without_resurrection() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("k", "old").unwrap();
        db.flush().unwrap();
        db.delete("k").unwrap();
        db.flush().unwrap();
        let saved: Vec<_> = [0, 1]
            .iter()
            .map(|&i| fs::read(dir.join(sst_name(i))).unwrap())
            .collect();
        db.compact().unwrap();
        assert_eq!(db.sstable_count(), 0, "everything was deleted");
        drop(db);
        for (i, bytes) in saved.iter().enumerate() {
            fs::write(dir.join(sst_name(i as u64)), bytes).unwrap(); // the unlinks never happened
        }

        let db = open(&dir);
        assert_eq!(db.get("k").unwrap(), None);
        assert!(!dir.join(sst_name(0)).exists() && !dir.join(sst_name(1)).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    // crash mid-compaction, before the commit: the inputs stay live and the
    // half-made output is deleted
    #[test]
    fn uncommitted_compaction_keeps_the_pre_compaction_set() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("k", "old").unwrap();
        db.flush().unwrap();
        db.put("k", "new").unwrap();
        db.flush().unwrap();
        drop(db);
        copy_table(&dir, 1, 2); // the merged output {k: new}, never committed

        let mut db = open(&dir);
        assert_eq!(db.get("k").unwrap(), Some("new".into()));
        assert!(dir.join(sst_name(0)).exists() && dir.join(sst_name(1)).exists());
        db.compact().unwrap(); // and the next compaction tidies up
        assert_eq!(db.sstable_count(), 1);
        assert_eq!(db.get("k").unwrap(), Some("new".into()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // a directory written before the manifest existed is adopted as-is
    #[test]
    fn directory_without_a_manifest_is_upgraded() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::remove_file(dir.join(MANIFEST_NAME)).unwrap();

        let db = open(&dir);
        assert_eq!(db.get("a").unwrap(), Some("1".into()));
        assert!(dir.join(MANIFEST_NAME).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    // a live table that's gone is an error, never silently skipped
    #[test]
    fn missing_live_table_refuses_to_open() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::remove_file(dir.join(sst_name(0))).unwrap();
        let err = LsmTree::open(dir.to_str().unwrap()).err().unwrap();
        assert!(err.to_string().contains("manifest lists"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    // ---- QA adversarial tests (issue #8) ----

    fn qa_sst_files(dir: &Path) -> std::collections::BTreeSet<u64> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| sst_id(&e.unwrap().path()))
            .collect()
    }

    fn qa_assert_no_stray(dir: &Path, db: &LsmTree, ctx: &str) {
        let live: std::collections::BTreeSet<u64> =
            db.manifest.version().live.keys().copied().collect();
        assert_eq!(
            qa_sst_files(dir),
            live,
            "{ctx}: sst files on disk != manifest live set"
        );
        let open_ids: std::collections::BTreeSet<u64> = db.tables().map(|t| t.id).collect();
        assert_eq!(open_ids, live, "{ctx}: open tables != manifest live set");
        for e in fs::read_dir(dir).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.ends_with(".tmp") && !name.ends_with(TMP_SUFFIX),
                "{ctx}: stray temp file {name}"
            );
        }
    }

    // (a) many flush/compact cycles with a reopen after each: data matches a
    // model, and the directory holds exactly the manifest's live tables
    #[test]
    fn qa_many_flush_compact_reopen_cycles_leave_no_strays() {
        let dir = temp_dir();
        let mut model: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for cycle in 0..25u32 {
            let mut db = open(&dir);
            qa_assert_no_stray(&dir, &db, &format!("cycle {cycle} after reopen"));
            for (k, v) in &model {
                assert_eq!(
                    db.get(k).unwrap().as_ref(),
                    Some(v),
                    "cycle {cycle} key {k}"
                );
            }
            for i in 0..8u32 {
                let k = format!("k{}", (cycle * 3 + i) % 20);
                if (cycle + i) % 5 == 0 {
                    db.delete(&k).unwrap();
                    model.remove(&k);
                } else {
                    let v = format!("v{cycle}-{i}");
                    db.put(&k, &v).unwrap();
                    model.insert(k, v);
                }
            }
            db.flush().unwrap();
            if cycle % 3 == 2 {
                db.compact().unwrap();
            }
            if cycle % 4 == 1 {
                db.put("unflushed", &cycle.to_string()).unwrap(); // stays in the wal
                model.insert("unflushed".into(), cycle.to_string());
            }
            qa_assert_no_stray(&dir, &db, &format!("cycle {cycle} before drop"));
        }
        let db = open(&dir);
        for k in (0..20).map(|i| format!("k{i}")) {
            assert_eq!(db.get(&k).unwrap(), model.get(&k).cloned(), "final {k}");
        }
        qa_assert_no_stray(&dir, &db, "final");
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    // (b) every single-byte corruption of a multi-edit MANIFEST: open either
    // succeeds with the full live set and all data, or errors without
    // deleting any sst file
    #[test]
    fn qa_corrupt_manifest_byte_never_loses_a_committed_table() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for i in 0..3 {
            db.put(&format!("k{i}"), &format!("v{i}")).unwrap();
            db.flush().unwrap(); // wal cleared each time: the data is only in sst-i
        }
        drop(db);
        let saved: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap() != "LOCK")
            .map(|p| {
                let b = fs::read(&p).unwrap();
                (p, b)
            })
            .collect();
        let man = dir.join(MANIFEST_NAME);
        let pristine = fs::read(&man).unwrap();
        let mut failures = Vec::new();
        for i in 0..pristine.len() {
            for (p, b) in &saved {
                fs::write(p, b).unwrap();
            }
            let _ = fs::remove_file(dir.join("MANIFEST.tmp"));
            let mut bad = pristine.clone();
            bad[i] ^= 0xFF;
            fs::write(&man, &bad).unwrap();
            match LsmTree::open(dir.to_str().unwrap()) {
                Ok(db) => {
                    let live = db.manifest.version().live.clone();
                    let reads: Vec<_> = (0..3).map(|k| db.get(&format!("k{k}")).unwrap()).collect();
                    let ok = live == [(0, 0), (1, 0), (2, 0)].into_iter().collect()
                        && reads
                            .iter()
                            .enumerate()
                            .all(|(k, r)| r == &Some(format!("v{k}")));
                    if !ok {
                        failures.push(format!(
                            "byte {i}/{}: open Ok but live={live:?} reads={reads:?} on_disk={:?}",
                            pristine.len(),
                            qa_sst_files(&dir)
                        ));
                    }
                }
                Err(_) => {
                    for id in 0..3u64 {
                        if !dir.join(sst_name(id)).exists() {
                            failures.push(format!("byte {i}: open Err but deleted sst {id}"));
                        }
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{} bad outcomes:\n{}",
            failures.len(),
            failures.join("\n")
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    // (c) a MANIFEST.tmp from a rewrite that crashed before its rename -
    // here a well-formed manifest naming a different (empty) live set - is
    // deleted at open, and the real MANIFEST decides the live set
    #[test]
    fn qa_leftover_manifest_tmp_is_ignored_and_deleted() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.flush().unwrap();
        db.put("b", "2").unwrap();
        db.flush().unwrap();
        drop(db);
        let other = temp_dir();
        fs::create_dir_all(&other).unwrap();
        drop(Manifest::create(&crate::env::std_env(), &other, Version::default()).unwrap());
        for tmp in [
            fs::read(other.join(MANIFEST_NAME)).unwrap(),
            b"\x00garbage\xff".to_vec(),
        ] {
            fs::write(dir.join("MANIFEST.tmp"), &tmp).unwrap();
            let db = open(&dir);
            assert!(
                !dir.join("MANIFEST.tmp").exists(),
                "MANIFEST.tmp not deleted"
            );
            assert_eq!(db.sstable_count(), 2);
            assert_eq!(db.get("a").unwrap(), Some("1".into()));
            assert_eq!(db.get("b").unwrap(), Some("2".into()));
            qa_assert_no_stray(&dir, &db, "after tmp");
        }
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&other).unwrap();
    }

    // (d) a garbage sst-000099.sst next to a valid manifest is deleted at
    // open, and later flushes don't collide with anything
    #[test]
    fn qa_stray_garbage_sst_refuses_open_until_moved_aside() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::write(dir.join(sst_name(99)), b"not an sstable at all").unwrap();

        // newer than the manifest and unreadable: only disk damage makes
        // that, so open refuses rather than run without it
        let err = LsmTree::open(dir.to_str().unwrap()).err().unwrap();
        assert!(err.to_string().contains("move it aside"), "{err}");
        fs::rename(dir.join(sst_name(99)), dir.join("sst-000099.bad")).unwrap();
        let mut db = open(&dir);
        db.put("b", "2").unwrap();
        db.flush().unwrap();
        db.put("c", "3").unwrap();
        db.flush().unwrap();
        qa_assert_no_stray(&dir, &db, "after flushes");
        drop(db);
        let db = open(&dir);
        for (k, v) in [("a", "1"), ("b", "2"), ("c", "3")] {
            assert_eq!(db.get(k).unwrap(), Some(v.into()));
        }
        assert_eq!(db.sstable_count(), 3);
        qa_assert_no_stray(&dir, &db, "after reopen");
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn segments_on_disk(dir: &Path) -> Vec<u64> {
        let mut seqs: Vec<u64> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| segment_seq(&e.unwrap().path()))
            .collect();
        seqs.sort_unstable();
        seqs
    }

    // enough writes to cross several segment boundaries, then a reopen
    #[test]
    fn recovery_reads_every_segment_in_order() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for i in 0..400 {
            db.put(&format!("k{}", i % 50), &format!("v{i}")).unwrap();
        }
        drop(db);
        assert!(
            segments_on_disk(&dir).len() > 2,
            "{:?}",
            segments_on_disk(&dir)
        );

        let db = open(&dir);
        for k in 0..50 {
            // the last write to k{k} was i = 350 + k: order across segments held
            assert_eq!(
                db.get(&format!("k{k}")).unwrap(),
                Some(format!("v{}", 350 + k))
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flush_deletes_the_segments_it_covered() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for i in 0..200 {
            db.put(&format!("k{i}"), "some value").unwrap();
        }
        let before = segments_on_disk(&dir);
        assert!(before.len() > 1);
        db.flush().unwrap();
        let after = segments_on_disk(&dir);
        assert_eq!(
            after,
            vec![before.last().unwrap() + 1],
            "only the fresh segment is left"
        );
        assert_eq!(
            fs::metadata(dir.join(segment_name(after[0])))
                .unwrap()
                .len(),
            16
        );
        drop(db);
        assert_eq!(open(&dir).get("k7").unwrap(), Some("some value".into()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // crash after a flush committed but before its old segments were deleted:
    // they must not be replayed over newer data
    #[test]
    fn obsolete_segment_left_by_a_crash_is_not_replayed() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("k", "old").unwrap();
        let first = fs::read(dir.join(segment_name(0))).unwrap();
        db.flush().unwrap();
        db.put("k", "new").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::write(dir.join(segment_name(0)), first).unwrap(); // the delete never happened

        let db = open(&dir);
        assert_eq!(db.get("k").unwrap(), Some("new".into()));
        assert!(!dir.join(segment_name(0)).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    // only the newest segment can be torn by a crash; an older one with a torn
    // tail has later writes behind the damage
    #[test]
    fn torn_tail_in_an_older_segment_refuses_to_open() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for i in 0..200 {
            db.put(&format!("k{i}"), "some value").unwrap();
        }
        drop(db);
        let path = dir.join(segment_name(0));
        let len = fs::metadata(&path).unwrap().len();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(len - 3)
            .unwrap();
        let before = fs::read(&path).unwrap();

        assert!(LsmTree::open(dir.to_str().unwrap()).is_err());
        assert_eq!(fs::read(&path).unwrap(), before, "left untouched");
        fs::remove_dir_all(&dir).unwrap();
    }

    // a directory from before segments: its data.wal is replayed first and
    // deleted once a flush commits
    #[test]
    fn legacy_wal_is_replayed_then_retired_by_a_flush() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join(LEGACY_WAL);
        let mut wal = Wal::open(&crate::env::std_env(), legacy.to_str().unwrap()).unwrap();
        wal.put("a", "legacy").unwrap();
        wal.put("b", "legacy").unwrap();
        drop(wal);

        let mut db = open(&dir);
        assert_eq!(db.get("a").unwrap(), Some("legacy".into()));
        db.put("b", "segment").unwrap(); // newer than the legacy log
        drop(db);
        let mut db = open(&dir);
        assert_eq!(db.get("b").unwrap(), Some("segment".into()));
        db.flush().unwrap();
        assert!(!legacy.exists());
        drop(db);
        let db = open(&dir);
        assert_eq!(db.get("a").unwrap(), Some("legacy".into()));
        assert_eq!(db.get("b").unwrap(), Some("segment".into()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // ---- QA #9 adversarial ----

    fn qa_snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let p = e.unwrap().path();
                let b = fs::read(&p).unwrap();
                (p, b)
            })
            .collect()
    }

    fn restore(dir: &Path, snap: &[(PathBuf, Vec<u8>)]) {
        fs::remove_dir_all(dir).unwrap();
        fs::create_dir_all(dir).unwrap();
        for (p, b) in snap {
            fs::write(p, b).unwrap();
        }
    }

    // (a) crash right after rotation: the new segment holds only a 5-byte
    // prefix of its header, the data sits in the previous segment. Open must
    // succeed with everything, and so must the open after that (when the
    // reset segment is no longer the newest).
    #[test]
    fn qa_torn_header_in_freshly_rotated_segment() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for i in 0..300 {
            db.put(&format!("k{i}"), &format!("v{i}")).unwrap();
        }
        drop(db);
        let last = *segments_on_disk(&dir).last().unwrap();
        let hdr = crate::record::header(crate::record::WAL_MAGIC, 7);
        fs::write(dir.join(segment_name(last + 1)), &hdr[..5]).unwrap();

        let mut db = LsmTree::open(dir.to_str().unwrap()).expect("open after torn header");
        for i in 0..300 {
            assert_eq!(db.get(&format!("k{i}")).unwrap(), Some(format!("v{i}")));
        }
        db.put("after", "1").unwrap();
        drop(db);
        let db = LsmTree::open(dir.to_str().unwrap()).expect("second open after torn header");
        for i in 0..300 {
            assert_eq!(db.get(&format!("k{i}")).unwrap(), Some(format!("v{i}")));
        }
        assert_eq!(db.get("after").unwrap(), Some("1".into()));
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    // (b) byte flips in a NON-newest segment: open must error, or replay
    // exactly the original data. Never succeed with a record missing.
    #[test]
    fn qa_byte_flip_in_older_segment_never_silently_drops() {
        let dir = temp_dir();
        let mut db = open(&dir);
        let n = 400;
        for i in 0..n {
            db.put(&format!("k{i:04}"), &format!("value-{i}")).unwrap();
        }
        drop(db);
        let segs = segments_on_disk(&dir);
        assert!(segs.len() >= 3, "{segs:?}");
        let snap = qa_snapshot(&dir);
        let target = dir.join(segment_name(segs[0]));
        let clean = fs::read(&target).unwrap();
        let (mut errs, mut oks) = (0, 0);
        for at in 0..clean.len() {
            for mask in [0x01u8, 0xFF] {
                restore(&dir, &snap);
                let mut bad = clean.clone();
                bad[at] ^= mask;
                fs::write(&target, &bad).unwrap();
                match LsmTree::open(dir.to_str().unwrap()) {
                    Err(_) => {
                        errs += 1;
                        assert_eq!(
                            fs::read(&target).unwrap(),
                            bad,
                            "byte {at}: modified on error"
                        );
                    }
                    Ok(db) => {
                        oks += 1;
                        for i in 0..n {
                            assert_eq!(
                                db.get(&format!("k{i:04}")).unwrap(),
                                Some(format!("value-{i}")),
                                "byte {at} mask {mask:#x}: record {i} silently lost/changed"
                            );
                        }
                    }
                }
            }
        }
        eprintln!("qa flip older segment: {errs} errors, {oks} benign");
        fs::remove_dir_all(&dir).unwrap();
    }

    // (c) 30 open/write/close cycles with no flush
    #[test]
    fn qa_thirty_reopen_cycles_without_flush() {
        let dir = temp_dir();
        for c in 0..30 {
            let mut db = open(&dir);
            for k in 0..=c {
                assert_eq!(
                    db.get(&format!("c{k}")).unwrap().is_some(),
                    k < c,
                    "cycle {c} key {k}"
                );
            }
            db.put(&format!("c{c}"), &format!("v{c}")).unwrap();
            db.put("shared", &format!("v{c}")).unwrap();
        }
        let db = open(&dir);
        for c in 0..30 {
            assert_eq!(db.get(&format!("c{c}")).unwrap(), Some(format!("v{c}")));
        }
        assert_eq!(db.get("shared").unwrap(), Some("v29".into()));
        let segs = segments_on_disk(&dir);
        // reopening appends to the newest segment instead of starting one
        assert!(
            segs.len() <= 2,
            "segments piled up across reopens: {segs:?}"
        );
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    // ---- QA #10: leveled compaction, adversarial ----

    fn qa_model_check(db: &LsmTree, model: &std::collections::BTreeMap<String, String>, ctx: &str) {
        let scanned: Vec<(String, String)> = db
            .scan_merge()
            .unwrap()
            .live()
            .map(|e| e.unwrap())
            .collect();
        let want: Vec<(String, String)> =
            model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        assert_eq!(scanned, want, "{ctx}: scan != model");
        for (k, v) in model {
            assert_eq!(
                db.get(k).unwrap().as_deref(),
                Some(v.as_str()),
                "{ctx}: get {k}"
            );
        }
    }

    // a compaction whose every entry is a dropped tombstone writes no table.
    // The commit must still close the reservation (design: "the commit edit
    // clears it"), and the database must keep working across a reopen.
    #[test]
    fn qa_lvl_all_tombstone_compaction_has_no_outputs_and_clears_reservation() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        db.put("a", "1").unwrap();
        db.put("b", "1").unwrap();
        db.flush().unwrap();
        db.delete("a").unwrap();
        db.delete("b").unwrap();
        db.flush().unwrap();
        db.compact_levels().unwrap();
        assert_eq!(db.sstable_count(), 0, "{:?}", db.level_counts());
        assert_eq!(db.get("a").unwrap(), None);
        qa_assert_no_stray(&dir, &db, "after empty compaction");
        let reserved = db.manifest.version().reserved;
        drop(db);
        let mut db = open_small(&dir);
        assert_eq!(db.sstable_count(), 0);
        db.put("c", "1").unwrap();
        db.flush().unwrap();
        db.put("d", "1").unwrap();
        db.flush().unwrap();
        db.compact_levels().unwrap();
        assert_eq!(db.get("c").unwrap(), Some("1".into()));
        qa_assert_no_stray(&dir, &db, "after next compaction");
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(reserved, None, "zero-output commit left reservation open");
    }

    // crash after rsv with one finished output and one half-written (.tmp)
    // output; reopen, then a later real compaction must still work and the
    // stale reservation must not get in the way
    #[test]
    fn qa_lvl_crash_after_rsv_with_partial_outputs_then_compact_again() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        let mut model = std::collections::BTreeMap::new();
        for round in 0..3 {
            for k in 0..150 {
                let (key, val) = (format!("k{k:04}"), format!("r{round}-{k}"));
                db.put(&key, &val).unwrap();
                model.insert(key, val);
            }
            db.flush().unwrap();
            db.compact_levels().unwrap();
        }
        db.put("k0001", "fresh").unwrap();
        model.insert("k0001".into(), "fresh".into());
        db.flush().unwrap();
        let lo = db.next_id;
        db.manifest
            .append(&Edit {
                next: lo + 3,
                rsv: Some((lo, lo + 3)),
                ..Edit::default()
            })
            .unwrap();
        let mut stale = MemTable::new();
        stale.put("k0001".into(), "STALE".into());
        stale.put("zzz".into(), "ghost".into());
        SSTable::flush_from_memtable(&crate::env::std_env(), &stale, &dir.join(sst_name(lo)))
            .unwrap();
        let mut tmp = dir.join(sst_name(lo + 1)).into_os_string();
        tmp.push(TMP_SUFFIX);
        fs::write(&tmp, b"half a table").unwrap();
        drop(db);

        let mut db = open_small(&dir);
        assert!(!dir.join(sst_name(lo)).exists());
        assert!(!Path::new(&tmp).exists());
        qa_model_check(&db, &model, "after crash");
        qa_assert_no_stray(&dir, &db, "after crash");
        assert!(db.next_id >= lo + 3, "reserved ids must never be reused");
        for k in 0..150 {
            let (key, val) = (format!("k{k:04}"), format!("after-{k}"));
            db.put(&key, &val).unwrap();
            model.insert(key, val);
        }
        db.flush().unwrap();
        db.put("k0002", "x").unwrap();
        model.insert("k0002".into(), "x".into());
        db.flush().unwrap();
        db.compact_levels().unwrap();
        assert_levels_ok(&db);
        assert_eq!(db.level_counts()[0], 0);
        qa_model_check(&db, &model, "after new compaction");
        drop(db);
        let db = open_small(&dir);
        qa_model_check(&db, &model, "after reopen");
        qa_assert_no_stray(&dir, &db, "after reopen");
        fs::remove_dir_all(&dir).unwrap();
    }

    // crash after an L1->L2 commit but before unlinking its inputs (L1 and
    // L2 tables): leftovers are garbage and nothing older comes back
    #[test]
    fn qa_lvl_crash_after_leveled_commit_before_unlinks() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        let mut model = std::collections::BTreeMap::new();
        for k in 0..100 {
            db.put(&format!("k{k:04}"), "old").unwrap();
        }
        db.flush().unwrap();
        let l0: Vec<(usize, u64)> = db.levels[0].iter().map(|t| (0, t.id)).collect();
        db.run_compaction(&l0, 2).unwrap();
        for k in 0..100 {
            let key = format!("k{k:04}");
            if k % 3 == 0 {
                db.delete(&key).unwrap();
            } else {
                db.put(&key, "new").unwrap();
                model.insert(key, "new".to_string());
            }
        }
        db.flush().unwrap();
        let l0: Vec<(usize, u64)> = db.levels[0].iter().map(|t| (0, t.id)).collect();
        db.run_compaction(&l0, 1).unwrap();
        let mut inputs: Vec<(usize, u64)> = db.levels[1].iter().map(|t| (1, t.id)).collect();
        inputs.extend(db.levels[2].iter().map(|t| (2, t.id)));
        let saved: Vec<(PathBuf, Vec<u8>)> = db
            .tables()
            .map(|t| (t.sst.path().to_path_buf(), fs::read(t.sst.path()).unwrap()))
            .collect();
        db.run_compaction(&inputs, 2).unwrap();
        qa_model_check(&db, &model, "after commit");
        drop(db);
        for (p, b) in &saved {
            fs::write(p, b).unwrap(); // the unlinks never happened
        }
        let db = open_small(&dir);
        qa_model_check(&db, &model, "after reopen");
        qa_assert_no_stray(&dir, &db, "after reopen");
        fs::remove_dir_all(&dir).unwrap();
    }

    // values and tombstones spread over memtable, L0, L1, L2, L3: scan, range,
    // prefix and get must all see the newest version and hide tombstones
    #[test]
    fn qa_lvl_scans_across_every_level_return_newest_and_hide_tombstones() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        let mut model = std::collections::BTreeMap::new();
        let keys: Vec<String> = (0..40)
            .map(|i| format!("{}:{i:02}", ["p", "q"][i % 2]))
            .collect();
        // layer 0 = L3 (oldest) ... layer 4 = memtable (newest)
        for layer in 0..5u8 {
            for (i, key) in keys.iter().enumerate() {
                match (i + layer as usize) % 5 {
                    0 => {}
                    1 => {
                        db.delete(key).unwrap();
                        model.remove(key);
                    }
                    _ => {
                        let v = format!("L{layer}-{i}");
                        db.put(key, &v).unwrap();
                        model.insert(key.clone(), v);
                    }
                }
            }
            if layer < 4 {
                db.flush().unwrap();
                let l0: Vec<(usize, u64)> = db.levels[0].iter().map(|t| (0, t.id)).collect();
                let out = 3 - layer;
                if out > 0 {
                    db.run_compaction(&l0, out).unwrap();
                }
            }
        }
        assert!(
            db.level_counts().iter().all(|&c| c > 0),
            "{:?}",
            db.level_counts()
        );
        assert_levels_ok(&db);
        qa_model_check(&db, &model, "five layers");
        let prefix: Vec<_> = db
            .scan_merge()
            .unwrap()
            .with_prefix("q:")
            .live()
            .map(|e| e.unwrap())
            .collect();
        let want: Vec<_> = model
            .iter()
            .filter(|(k, _)| k.starts_with("q:"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(prefix, want);
        let range: Vec<_> = db
            .scan_merge()
            .unwrap()
            .with_range(Some("p:10"), Some("p:30"))
            .live()
            .map(|e| e.unwrap())
            .collect();
        let want: Vec<_> = model
            .range("p:10".to_string().."p:30".to_string())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(range, want);
        db.flush().unwrap();
        drop(db);
        let db = open_small(&dir);
        qa_model_check(&db, &model, "after reopen");
        fs::remove_dir_all(&dir).unwrap();
    }

    // a trivially moved table holding a tombstone keeps shadowing the deeper
    // value, at its new level, across reopen, and a final merge into L3 drops it
    #[test]
    fn qa_lvl_trivial_move_of_tombstone_table_survives_reopen() {
        let dir = temp_dir();
        let mut db = open_small(&dir);
        db.put("a", "deep").unwrap();
        db.put("m", "deep").unwrap();
        db.flush().unwrap();
        let l0: Vec<(usize, u64)> = db.levels[0].iter().map(|t| (0, t.id)).collect();
        db.run_compaction(&l0, 3).unwrap();
        db.delete("a").unwrap();
        db.put("b", "1").unwrap();
        db.flush().unwrap();
        let l0: Vec<(usize, u64)> = db.levels[0].iter().map(|t| (0, t.id)).collect();
        db.run_compaction(&l0, 1).unwrap();
        let id = db.levels[1][0].id;
        let files_before = qa_sst_files(&dir);
        db.run_compaction(&[(1, id)], 2).unwrap();
        assert_eq!(qa_sst_files(&dir), files_before, "a move rewrites nothing");
        assert_eq!(
            db.levels[2].iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![id]
        );
        assert_eq!(db.get("a").unwrap(), None);
        drop(db);
        let mut db = open_small(&dir);
        assert_eq!(db.manifest.version().live.get(&id), Some(&2));
        assert_eq!(db.get("a").unwrap(), None);
        assert_eq!(db.get("m").unwrap(), Some("deep".into()));
        let rows: Vec<_> = db
            .scan_merge()
            .unwrap()
            .live()
            .map(|e| e.unwrap())
            .collect();
        assert_eq!(
            rows,
            vec![("b".into(), "1".into()), ("m".into(), "deep".into())]
        );
        db.compact().unwrap();
        assert_eq!(db.get("a").unwrap(), None);
        for t in db.tables() {
            assert!(t
                .sst
                .iter_entries()
                .unwrap()
                .all(|e| e.unwrap().1.is_some()));
        }
        drop(db);
        let db = open_small(&dir);
        assert_eq!(db.get("a").unwrap(), None);
        qa_assert_no_stray(&dir, &db, "end");
        fs::remove_dir_all(&dir).unwrap();
    }

    // l0_trigger 0 is accepted by open_with; it must not turn every flush
    // into 16 empty compactions that each burn manifest edits and ids
    #[test]
    fn qa_lvl_l0_trigger_zero_does_not_spin_empty_compactions() {
        let dir = temp_dir();
        let opts = Options {
            l0_trigger: 0,
            ..small_opts()
        };
        let mut db = LsmTree::open_with(dir.to_str().unwrap(), opts).unwrap();
        db.compact_levels().unwrap();
        let next = db.next_id;
        let compactions = db.stats().compactions;
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            (compactions, next),
            (0, 0),
            "empty database ran compactions / burned ids"
        );
    }

    // ---- QA #12 (frozen memtable): adversarial tests ----

    type Qa12Model = std::collections::BTreeMap<String, Option<String>>;

    fn qa12_op(db: &mut LsmTree, model: &mut Qa12Model, seed: &mut u64, i: u64) {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        let k = format!("k{:03}", *seed % 150);
        if seed.is_multiple_of(5) {
            db.delete_no_flush(&k).unwrap();
            model.insert(k, None);
        } else {
            let v = format!("{k}@{i}-{}", "z".repeat((*seed % 40) as usize));
            db.put_no_flush(&k, &v).unwrap();
            model.insert(k, Some(v));
        }
    }

    fn qa12_check(db: &LsmTree, model: &Qa12Model, ctx: &str) {
        for (k, v) in model {
            assert_eq!(&db.get(k).unwrap(), v, "{ctx}: get {k}");
        }
        let live: Vec<(String, String)> = model
            .iter()
            .filter_map(|(k, v)| v.clone().map(|v| (k.clone(), v)))
            .collect();
        let scanned: Vec<_> = db
            .scan_merge()
            .unwrap()
            .live()
            .map(|e| e.unwrap())
            .collect();
        assert_eq!(scanned, live, "{ctx}: scan");
    }

    // crash (drop without commit) at each point of a flush while puts rotate
    // the wal several times (SEGMENT_MAX is 4096 under test); reopen must
    // match the model, and so must a later flush + reopen
    #[test]
    fn qa12_crash_mid_flush_with_wal_rotations_matches_model() {
        for variant in 0..4u64 {
            let dir = temp_dir();
            let mut model = Qa12Model::new();
            let mut seed = 0x1234_5678 + variant;
            let mut i = 0;
            {
                let mut db = open(&dir);
                db.set_memtable_capacity(4096);
                while !db.memtable_full() {
                    qa12_op(&mut db, &mut model, &mut seed, i);
                    i += 1;
                }
                let job = db.begin_flush(false).unwrap().expect("full memtable");
                let seq0 = db.wal_seq;
                for _ in 0..600 {
                    qa12_op(&mut db, &mut model, &mut seed, i);
                    i += 1;
                }
                assert!(
                    db.wal_seq >= seq0 + 3,
                    "v{variant}: wal did not rotate during flush"
                );
                let written = job.write();
                qa12_check(&db, &model, &format!("v{variant} mid-flush"));
                match variant {
                    0 => {} // crash: file written, never committed
                    1 => db.finish_flush(job, written).unwrap(),
                    2 => {
                        db.finish_flush(job, written).unwrap();
                        let job2 = db.begin_flush(true).unwrap().unwrap();
                        for _ in 0..200 {
                            qa12_op(&mut db, &mut model, &mut seed, i);
                            i += 1;
                        }
                        let _ = job2.write(); // crash before second commit
                    }
                    _ => {
                        let r = db.finish_flush(job, written.and(Err(io::Error::other("eio"))));
                        assert!(r.is_err());
                        qa12_check(&db, &model, "after failed finish");
                    }
                }
                qa12_check(&db, &model, &format!("v{variant} before crash"));
            }
            let mut db = open(&dir);
            qa12_check(&db, &model, &format!("v{variant} after reopen"));
            qa_assert_no_stray(&dir, &db, &format!("v{variant} after reopen"));
            db.flush().unwrap();
            drop(db);
            let db = open(&dir);
            qa12_check(&db, &model, &format!("v{variant} after flush+reopen"));
            qa_assert_no_stray(&dir, &db, &format!("v{variant} final"));
            drop(db);
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[cfg(unix)]
    #[repr(C)]
    struct Qa12RLimit {
        cur: u64,
        max: u64,
    }
    #[cfg(unix)]
    extern "C" {
        fn getrlimit(resource: i32, rlim: *mut Qa12RLimit) -> i32;
        fn setrlimit(resource: i32, rlim: *const Qa12RLimit) -> i32;
        fn signal(sig: i32, handler: usize) -> usize;
    }
    #[cfg(unix)]
    const QA12_RLIMIT_FSIZE: i32 = 1;
    #[cfg(unix)]
    const QA12_SIGXFSZ: i32 = 25;
    #[cfg(unix)]
    const QA12_SIG_IGN: usize = 1;

    // Real manifest write failure: RLIMIT_FSIZE caps the file size so the
    // commit's append fails (with `extra` bytes of the record landing first),
    // which poisons the handle. Process-wide limit, so ignored by default; run
    // alone: cargo test --lib qa12_poisoned -- --ignored --test-threads=1
    #[cfg(unix)]
    #[test]
    #[ignore]
    fn qa12_poisoned_manifest_on_commit_keeps_file_and_reopen_is_consistent() {
        unsafe { signal(QA12_SIGXFSZ, QA12_SIG_IGN) };
        for extra in [0u64, 7] {
            let dir = temp_dir();
            let mut model = Qa12Model::new();
            let mut seed = 99 + extra;
            let mut i = 0;
            let kept;
            {
                let mut db = open(&dir);
                for _ in 0..40 {
                    qa12_op(&mut db, &mut model, &mut seed, i);
                    i += 1;
                }
                db.flush().unwrap();
                for _ in 0..40 {
                    qa12_op(&mut db, &mut model, &mut seed, i);
                    i += 1;
                }
                let job = db.begin_flush(true).unwrap().unwrap();
                kept = job.path.clone();
                let written = job.write();
                assert!(written.is_ok());
                let len = fs::metadata(dir.join(MANIFEST_NAME)).unwrap().len();
                let mut old = Qa12RLimit { cur: 0, max: 0 };
                let r = unsafe {
                    assert_eq!(getrlimit(QA12_RLIMIT_FSIZE, &mut old), 0);
                    let lim = Qa12RLimit {
                        cur: len + extra,
                        max: old.max,
                    };
                    assert_eq!(setrlimit(QA12_RLIMIT_FSIZE, &lim), 0);
                    let r = db.finish_flush(job, written);
                    assert_eq!(setrlimit(QA12_RLIMIT_FSIZE, &old), 0);
                    r
                };
                assert!(r.is_err(), "extra={extra}: commit should fail");
                assert!(db.manifest.is_poisoned(), "extra={extra}: not poisoned");
                assert!(
                    kept.exists(),
                    "extra={extra}: table deleted though record may be on disk"
                );
                assert!(db.frozen.is_some());
                qa12_check(&db, &model, "after poisoned commit");
                for _ in 0..10 {
                    qa12_op(&mut db, &mut model, &mut seed, i);
                    i += 1;
                }
                assert!(
                    db.flush().is_err(),
                    "retry must fail on a poisoned manifest"
                );
                qa12_check(&db, &model, "after failed retry");
            }
            let mut db = open(&dir);
            qa12_check(&db, &model, &format!("extra={extra} after reopen"));
            qa_assert_no_stray(&dir, &db, &format!("extra={extra} after reopen"));
            for _ in 0..30 {
                qa12_op(&mut db, &mut model, &mut seed, i);
                i += 1;
            }
            db.flush().unwrap();
            db.compact().unwrap();
            drop(db);
            let db = open(&dir);
            qa12_check(&db, &model, &format!("extra={extra} final"));
            qa_assert_no_stray(&dir, &db, &format!("extra={extra} final"));
            drop(db);
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    // #70: a batch frame bigger than a segment lands whole in one segment
    // (rotation is checked before the append, never inside it), the next
    // write rotates, and on reopen the big frame, now in an older segment,
    // replays whole.
    #[test]
    fn a_batch_frame_bigger_than_a_segment_stays_in_one_segment() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("first", "1").unwrap();
        let seq0 = db.wal_seq;
        let value = "v".repeat(1000);
        let keys: Vec<String> = (0..20).map(|i| format!("big{i:02}")).collect();
        let entries: Vec<(&str, Option<&str>)> = keys
            .iter()
            .map(|k| (k.as_str(), Some(value.as_str())))
            .collect();
        db.commit_group(&entries, &mut NoTrace).unwrap();
        assert_eq!(db.wal_seq, seq0, "the frame went into the current segment");
        assert!(
            db.wal.len() > SEGMENT_MAX,
            "the frame is bigger than a segment"
        );
        db.put("after", "2").unwrap();
        assert_eq!(db.wal_seq, seq0 + 1, "the next write rotated");
        drop(db);

        let db = open(&dir);
        assert_eq!(db.get("first").unwrap().as_deref(), Some("1"));
        assert_eq!(db.get("after").unwrap().as_deref(), Some("2"));
        for k in &keys {
            assert_eq!(db.get(k).unwrap().as_deref(), Some(value.as_str()));
        }
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }
}
